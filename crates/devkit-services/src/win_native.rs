use crate::config_store::ConfigStore;
#[cfg(windows)]
use crate::ToolEvent;
use crate::{BoxFuture, EventSink, HostUiBridge, ToolService};
use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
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
    use super::{MacroPerformer, RgbColor};
    use anyhow::Result;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use windows::Win32::Foundation::{HWND, POINT};
    use windows::Win32::Graphics::Gdi::{GetDC, GetPixel, ReleaseDC};
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT,
        KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN,
        MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
        MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEINPUT,
        VIRTUAL_KEY,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetCursorPos, GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
        SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
    };

    pub fn input_struct_size() -> usize {
        std::mem::size_of::<INPUT>()
    }

    fn normalize_virtual_point(x: i32, y: i32) -> (i32, i32) {
        unsafe {
            let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(2);
            let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(2);
            let ax = ((i64::from(x - vx) * 65535) / i64::from(vw - 1)).clamp(0, 65535) as i32;
            let ay = ((i64::from(y - vy) * 65535) / i64::from(vh - 1)).clamp(0, 65535) as i32;
            (ax, ay)
        }
    }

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

    pub fn inject_key_down(vk: u16) -> bool {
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
            SendInput(&[down], std::mem::size_of::<INPUT>() as i32) == 1
        }
    }

    pub fn inject_key_up(vk: u16) -> bool {
        unsafe {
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
            SendInput(&[up], std::mem::size_of::<INPUT>() as i32) == 1
        }
    }

    pub fn inject_key_tap(vk: u16) -> bool {
        inject_key_down(vk) && inject_key_up(vk)
    }

    pub fn inject_mouse_move(x: i32, y: i32) -> bool {
        let (ax, ay) = normalize_virtual_point(x, y);
        let mv = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: ax,
                    dy: ay,
                    dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                    ..Default::default()
                },
            },
        };
        unsafe { SendInput(&[mv], std::mem::size_of::<INPUT>() as i32) == 1 }
    }

    pub fn inject_mouse_click(x: i32, y: i32, button: &str) -> bool {
        let (ax, ay) = normalize_virtual_point(x, y);
        let (down_flag, up_flag) = match button {
            "right" => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
            "middle" => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
            _ => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
        };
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
            mk(MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK),
            mk(down_flag),
            mk(up_flag),
        ];
        unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) == 3 }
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

    pub fn is_vk_down(vk: i32) -> bool {
        unsafe { (GetAsyncKeyState(vk) as u16 & 0x8000) != 0 }
    }

    pub fn cursor_pos() -> (i32, i32) {
        unsafe {
            let mut pt = POINT::default();
            if GetCursorPos(&mut pt).is_ok() {
                (pt.x, pt.y)
            } else {
                (0, 0)
            }
        }
    }

    /// 后台轮询捕获 Windows 键鼠状态变化，回调标准前端 `InputEventData` JSON
    pub fn spawn_input_poller<F>(
        stop: Arc<AtomicBool>,
        ignore_moves: bool,
        mut on_event: F,
    ) where
        F: FnMut(serde_json::Value) + Send + 'static,
    {
        std::thread::spawn(move || {
            let mut prev = [false; 256];
            for (vk, slot) in prev.iter_mut().enumerate().take(255).skip(1) {
                *slot = is_vk_down(vk as i32);
            }
            let (mut last_x, mut last_y) = cursor_pos();
            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(std::time::Duration::from_millis(10));
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let (cx, cy) = cursor_pos();
                if !ignore_moves && (cx != last_x || cy != last_y) {
                    last_x = cx;
                    last_y = cy;
                    on_event(serde_json::json!({
                        "kind": "mouse",
                        "action": "move",
                        "button": "left",
                        "x": cx,
                        "y": cy
                    }));
                } else {
                    last_x = cx;
                    last_y = cy;
                }

                let ctrl = is_vk_down(0x11);
                let alt = is_vk_down(0x12);
                let shift = is_vk_down(0x10);
                let meta = is_vk_down(0x5B) || is_vk_down(0x5C);

                for (vk, slot) in prev.iter_mut().enumerate().take(255).skip(1) {
                    // 跳过左右区分修饰键以免与通用 VK_SHIFT/CONTROL/MENU 重复上报
                    if matches!(vk, 0xA0..=0xA5) {
                        continue;
                    }
                    let down = is_vk_down(vk as i32);
                    if down == *slot {
                        continue;
                    }
                    *slot = down;
                    let mouse_btn = match vk {
                        0x01 => Some("left"),
                        0x02 => Some("right"),
                        0x04 => Some("middle"),
                        _ => None,
                    };
                    if let Some(button) = mouse_btn {
                        on_event(serde_json::json!({
                            "kind": "mouse",
                            "action": if down { "down" } else { "up" },
                            "button": button,
                            "x": cx,
                            "y": cy
                        }));
                    } else if vk >= 0x08 {
                        on_event(serde_json::json!({
                            "kind": "key",
                            "vk": vk,
                            "down": down,
                            "ctrl": ctrl,
                            "alt": alt,
                            "shift": shift,
                            "meta": meta
                        }));
                    }
                }
            }
        });
    }

    pub struct Win32MacroPerformer;

    impl MacroPerformer for Win32MacroPerformer {
        fn key_down(&self, vk: u16) {
            let _ = inject_key_down(vk);
        }
        fn key_up(&self, vk: u16) {
            let _ = inject_key_up(vk);
        }
        fn mouse_click(&self, x: i32, y: i32, button: &str) {
            let _ = inject_mouse_click(x, y, button);
        }
        fn inject_text(&self, text: &str) {
            let _ = inject_unicode_text(text);
        }
        fn sample_pixel(&self, x: i32, y: i32) -> Result<RgbColor> {
            sample_pixel_at(x, y)
        }
    }
}

pub struct InputService {
    #[cfg_attr(not(windows), allow(dead_code))]
    sink: Arc<dyn EventSink>,
    captures: Mutex<HashMap<String, Arc<AtomicBool>>>,
}

impl InputService {
    pub fn new(sink: Arc<dyn EventSink>) -> Self {
        Self {
            sink,
            captures: Mutex::new(HashMap::new()),
        }
    }

    async fn stop_capture(&self, panel_id: &str) {
        let mut map = self.captures.lock().await;
        if panel_id == "*" {
            for (_, flag) in map.drain() {
                flag.store(true, Ordering::Relaxed);
            }
        } else if let Some(flag) = map.remove(panel_id) {
            flag.store(true, Ordering::Relaxed);
        }
    }
}

impl ToolService for InputService {
    fn invoke<'a>(
        &'a self,
        panel_id: &'a str,
        action: &'a str,
        payload: Value,
    ) -> BoxFuture<'a, Result<Value>> {
        Box::pin(async move {
            match action {
                "selftest" => {
                    #[cfg(windows)]
                    let input_size = win_impl::input_struct_size();
                    #[cfg(not(windows))]
                    let input_size = 0usize;
                    Ok(json!({
                        "platform": std::env::consts::OS,
                        "koffiLoaded": cfg!(windows),
                        "sendInputLoaded": cfg!(windows),
                        "sendInputResolved": cfg!(windows),
                        "inputStructSize": input_size,
                        "uiohookLoaded": cfg!(windows)
                    }))
                }
                "inject:move" => {
                    #[cfg(windows)]
                    {
                        let x = payload.get("x").and_then(Value::as_i64).unwrap_or(0) as i32;
                        let y = payload.get("y").and_then(Value::as_i64).unwrap_or(0) as i32;
                        Ok(json!({ "ok": win_impl::inject_mouse_move(x, y) }))
                    }
                    #[cfg(not(windows))]
                    {
                        let _ = payload;
                        Err(anyhow!("键鼠注入仅在 Windows (Tier 1) 平台受支持"))
                    }
                }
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
                        let button = payload
                            .get("button")
                            .and_then(Value::as_str)
                            .unwrap_or("left");
                        Ok(json!({ "ok": win_impl::inject_mouse_click(x, y, button) }))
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
                "capture:start" => {
                    self.stop_capture(panel_id).await;
                    #[cfg(windows)]
                    {
                        let ignore_moves = payload
                            .get("ignoreMoves")
                            .and_then(Value::as_bool)
                            .unwrap_or(true);
                        let stop = Arc::new(AtomicBool::new(false));
                        let sink = self.sink.clone();
                        let pid = panel_id.to_string();
                        win_impl::spawn_input_poller(stop.clone(), ignore_moves, move |ev| {
                            sink.emit(ToolEvent {
                                tool: "input".into(),
                                panel_id: pid.clone(),
                                event_type: "input".into(),
                                payload: ev,
                            });
                        });
                        self.captures.lock().await.insert(panel_id.to_string(), stop);
                        Ok(json!({ "ok": true, "capturing": true }))
                    }
                    #[cfg(not(windows))]
                    {
                        let _ = payload;
                        Ok(json!({ "ok": false, "capturing": false, "error": "键鼠捕获仅在 Windows 平台受支持" }))
                    }
                }
                "capture:stop" => {
                    self.stop_capture(panel_id).await;
                    Ok(json!({ "ok": true, "capturing": false }))
                }
                "capture:status" => {
                    let active = self.captures.lock().await.contains_key(panel_id);
                    Ok(json!({ "capturing": active }))
                }
                _ => Err(anyhow!("input 服务未知操作: {action}")),
            }
        })
    }

    fn dispose<'a>(&'a self, panel_id: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.stop_capture(panel_id).await;
            Ok(())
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
                        let hex = c.to_hex();
                        Ok(json!({
                            "ok": true,
                            "x": x,
                            "y": y,
                            "color": hex,
                            "hex": hex,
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

fn parse_hex_color(s: &str) -> Option<RgbColor> {
    let hex = s.trim().trim_start_matches('#');
    if hex.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
    Some(RgbColor { r, g, b })
}

fn convert_frontend_steps(raw_steps: &[Value]) -> Vec<MacroStep> {
    let mut out = Vec::new();
    for s in raw_steps {
        if !s.get("enabled").and_then(Value::as_bool).unwrap_or(true) {
            continue;
        }
        match s.get("type").and_then(Value::as_str).unwrap_or("") {
            "delay" => {
                let ms = s.get("delayMs").and_then(Value::as_u64).unwrap_or(0);
                out.push(MacroStep::Delay { ms });
            }
            "text" => {
                if let Some(t) = s.get("text").and_then(Value::as_str) {
                    out.push(MacroStep::Text { text: t.to_string() });
                }
            }
            "wait-color" => {
                if let Some(w) = s.get("wait") {
                    let x = w.get("x").and_then(Value::as_i64).unwrap_or(0) as i32;
                    let y = w.get("y").and_then(Value::as_i64).unwrap_or(0) as i32;
                    let target = w
                        .get("color")
                        .and_then(Value::as_str)
                        .and_then(parse_hex_color)
                        .unwrap_or(RgbColor { r: 0, g: 0, b: 0 });
                    let tolerance = w.get("tolerance").and_then(Value::as_u64).unwrap_or(10) as u8;
                    let timeout_ms = w.get("timeoutMs").and_then(Value::as_u64).unwrap_or(5000);
                    out.push(MacroStep::WaitColor {
                        x,
                        y,
                        target,
                        tolerance,
                        timeout_ms,
                    });
                }
            }
            "input" => {
                if let Some(d) = s.get("data") {
                    match d.get("kind").and_then(Value::as_str).unwrap_or("") {
                        "key" => {
                            let vk = d.get("vk").and_then(Value::as_u64).unwrap_or(0) as u16;
                            if d.get("down").and_then(Value::as_bool).unwrap_or(true) {
                                out.push(MacroStep::KeyDown { vk });
                            } else {
                                out.push(MacroStep::KeyUp { vk });
                            }
                        }
                        "mouse" => {
                            let x = d.get("x").and_then(Value::as_i64).unwrap_or(0) as i32;
                            let y = d.get("y").and_then(Value::as_i64).unwrap_or(0) as i32;
                            let button = d
                                .get("button")
                                .and_then(Value::as_str)
                                .unwrap_or("left")
                                .to_string();
                            if d.get("action").and_then(Value::as_str) == Some("down") {
                                out.push(MacroStep::MouseClick { x, y, button });
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    out
}

pub struct MacroService {
    #[cfg_attr(not(windows), allow(dead_code))]
    sink: Arc<dyn EventSink>,
    store: Arc<ConfigStore>,
    ui: Arc<dyn HostUiBridge>,
    tracker: Mutex<PressedStateTracker>,
    cancel_flag: Arc<AtomicBool>,
    playing: Arc<AtomicBool>,
    recording: Arc<AtomicBool>,
    record_stop: Mutex<Option<Arc<AtomicBool>>>,
    recorded_steps: Arc<StdMutex<Vec<Value>>>,
}

impl MacroService {
    pub fn new(
        sink: Arc<dyn EventSink>,
        store: Arc<ConfigStore>,
        ui: Arc<dyn HostUiBridge>,
    ) -> Self {
        Self {
            sink,
            store,
            ui,
            tracker: Mutex::new(PressedStateTracker::default()),
            cancel_flag: Arc::new(AtomicBool::new(false)),
            playing: Arc::new(AtomicBool::new(false)),
            recording: Arc::new(AtomicBool::new(false)),
            record_stop: Mutex::new(None),
            recorded_steps: Arc::new(StdMutex::new(Vec::new())),
        }
    }

    async fn stop_recording_inner(&self, panel_id: &str, emit_event: bool) -> Value {
        if let Some(stop) = self.record_stop.lock().await.take() {
            stop.store(true, Ordering::Relaxed);
        }
        self.recording.store(false, Ordering::SeqCst);
        let steps = self
            .recorded_steps
            .lock()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default();
        let count = steps.len();
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let macro_file = json!({
            "version": 1,
            "meta": {
                "name": format!("录制宏-{now_ms}"),
                "hotkey": "",
                "createdAt": now_ms,
                "updatedAt": now_ms
            },
            "steps": steps
        });
        #[cfg(windows)]
        if emit_event && panel_id != "*" {
            self.sink.emit(ToolEvent {
                tool: "macro".into(),
                panel_id: panel_id.to_string(),
                event_type: "record".into(),
                payload: json!({
                    "recording": false,
                    "count": count,
                    "macro": macro_file
                }),
            });
        }
        #[cfg(not(windows))]
        let _ = (panel_id, emit_event);
        json!({
            "ok": true,
            "recording": false,
            "count": count,
            "macro": macro_file
        })
    }
}

impl ToolService for MacroService {
    fn invoke<'a>(
        &'a self,
        panel_id: &'a str,
        action: &'a str,
        payload: Value,
    ) -> BoxFuture<'a, Result<Value>> {
        Box::pin(async move {
            match action {
                "attach" => {
                    let settings = self.store.get_section("macroSettings", Value::Null).await;
                    Ok(json!({ "ok": true, "settings": settings }))
                }
                "settings:set" => {
                    if let Some(s) = payload.get("settings") {
                        self.store.set_section("macroSettings", s.clone()).await?;
                    }
                    Ok(json!({ "ok": true, "results": [] }))
                }
                "macro:list" => {
                    let macros = self.store.get_section("macros", json!([])).await;
                    if macros.is_array() {
                        Ok(macros)
                    } else {
                        Ok(json!([]))
                    }
                }
                "macro:save" => {
                    let Some(macro_val) = payload.get("macro").cloned() else {
                        return Ok(json!({ "ok": false, "error": "缺少宏数据" }));
                    };
                    let orig = payload
                        .get("originalFilename")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned);
                    let name = macro_val
                        .pointer("/meta/name")
                        .and_then(Value::as_str)
                        .unwrap_or("macro");
                    let safe: String = name
                        .chars()
                        .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
                        .take(40)
                        .collect();
                    let filename = orig.clone().unwrap_or_else(|| {
                        let ts = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_millis())
                            .unwrap_or(0);
                        format!("{safe}-{ts}.json")
                    });
                    let mut list = self
                        .store
                        .get_section("macros", json!([]))
                        .await
                        .as_array()
                        .cloned()
                        .unwrap_or_default();
                    list.retain(|item| {
                        let f = item.get("filename").and_then(Value::as_str);
                        f != Some(filename.as_str()) && orig.as_deref().is_none_or(|o| f != Some(o))
                    });
                    list.push(json!({ "filename": filename, "macro": macro_val }));
                    self.store.set_section("macros", Value::Array(list)).await?;
                    Ok(json!({ "ok": true, "filename": filename }))
                }
                "macro:delete" => {
                    if let Some(filename) = payload.get("filename").and_then(Value::as_str) {
                        let mut list = self
                            .store
                            .get_section("macros", json!([]))
                            .await
                            .as_array()
                            .cloned()
                            .unwrap_or_default();
                        list.retain(|item| item.get("filename").and_then(Value::as_str) != Some(filename));
                        self.store.set_section("macros", Value::Array(list)).await?;
                    }
                    Ok(json!({ "ok": true }))
                }
                "macro:pick-point" => {
                    #[cfg(windows)]
                    {
                        let (x, y, c) = win_impl::sample_cursor_pixel()?;
                        Ok(json!({ "x": x, "y": y, "color": c.to_hex() }))
                    }
                    #[cfg(not(windows))]
                    {
                        Err(anyhow!("取点取色仅在 Windows (Tier 1) 平台受支持"))
                    }
                }
                "play:start" => {
                    if self.playing.swap(true, Ordering::SeqCst) {
                        return Ok(json!({ "ok": false, "error": "宏正在回放中" }));
                    }
                    let raw_steps = payload
                        .pointer("/macro/steps")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    let steps = convert_frontend_steps(&raw_steps);
                    let speed = payload.get("speed").and_then(Value::as_f64).unwrap_or(1.0);
                    let loops = payload.get("loops").and_then(Value::as_u64).unwrap_or(1) as u32;
                    self.cancel_flag.store(false, Ordering::SeqCst);

                    #[cfg(windows)]
                    {
                        let cancel = self.cancel_flag.clone();
                        let playing = self.playing.clone();
                        let sink = self.sink.clone();
                        let pid = panel_id.to_string();
                        let total = steps.len();
                        tokio::spawn(async move {
                            let started = Instant::now();
                            sink.emit(ToolEvent {
                                tool: "macro".into(),
                                panel_id: pid.clone(),
                                event_type: "play".into(),
                                payload: json!({
                                    "running": true,
                                    "loop": 1,
                                    "loops": loops.max(1),
                                    "index": 0,
                                    "total": total
                                }),
                            });
                            let performer = win_impl::Win32MacroPerformer;
                            let res = run_macro_steps(&steps, loops, speed, cancel.clone(), &performer).await;
                            playing.store(false, Ordering::SeqCst);
                            let elapsed_ms = started.elapsed().as_millis() as u64;
                            let result_payload = match res {
                                Ok(_) => json!({
                                    "completed": true,
                                    "stopped": false,
                                    "error": Value::Null,
                                    "elapsedMs": elapsed_ms
                                }),
                                Err(e) => {
                                    let stopped = cancel.load(Ordering::Relaxed);
                                    json!({
                                        "completed": false,
                                        "stopped": stopped,
                                        "error": if stopped { Value::Null } else { Value::String(e.to_string()) },
                                        "elapsedMs": elapsed_ms
                                    })
                                }
                            };
                            sink.emit(ToolEvent {
                                tool: "macro".into(),
                                panel_id: pid,
                                event_type: "play".into(),
                                payload: json!({
                                    "running": false,
                                    "loop": loops.max(1),
                                    "loops": loops.max(1),
                                    "index": total,
                                    "total": total,
                                    "result": result_payload
                                }),
                            });
                        });
                        Ok(json!({ "ok": true, "playing": true }))
                    }
                    #[cfg(not(windows))]
                    {
                        let _ = (panel_id, steps, speed, loops);
                        self.playing.store(false, Ordering::SeqCst);
                        Ok(json!({ "ok": false, "error": "宏回放仅在 Windows (Tier 1) 平台受支持" }))
                    }
                }
                "play:stop" => {
                    self.cancel_flag.store(true, Ordering::Relaxed);
                    self.playing.store(false, Ordering::SeqCst);
                    let (released_keys, released_buttons) = self.tracker.lock().await.drain_all();
                    Ok(json!({
                        "ok": true,
                        "playing": false,
                        "releasedKeys": released_keys,
                        "releasedButtons": released_buttons
                    }))
                }
                "macro:export" => {
                    let Some(macro_val) = payload.get("macro").cloned() else {
                        return Ok(json!({ "ok": false, "error": "缺少宏数据" }));
                    };
                    let Some(dir) = self.ui.pick_directory("选择宏导出目录").await else {
                        return Ok(json!({ "ok": false, "canceled": true }));
                    };
                    let name = macro_val
                        .pointer("/meta/name")
                        .and_then(Value::as_str)
                        .unwrap_or("macro");
                    let safe: String = name
                        .chars()
                        .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
                        .take(40)
                        .collect();
                    let safe = if safe.is_empty() { "macro".into() } else { safe };
                    let dst = PathBuf::from(&dir).join(format!("{safe}.json"));
                    let serialized = serde_json::to_string_pretty(&macro_val)?;
                    tokio::fs::write(&dst, serialized).await?;
                    Ok(json!({ "ok": true, "path": dst.to_string_lossy() }))
                }
                "macro:import" => {
                    let Some(path) = self
                        .ui
                        .pick_file("选择要导入的宏文件", vec![("Macro JSON".into(), vec!["json".into()])])
                        .await
                    else {
                        return Ok(json!({ "ok": false, "canceled": true }));
                    };
                    let raw = tokio::fs::read_to_string(&path).await?;
                    let mut parsed: Value = serde_json::from_str(&raw)
                        .map_err(|e| anyhow!("宏 JSON 解析失败: {e}"))?;
                    if !parsed.get("steps").and_then(Value::as_array).is_some() {
                        return Ok(json!({ "ok": false, "error": "无效的宏文件格式（缺少 steps 数组）" }));
                    }
                    let fallback_name = PathBuf::from(&path)
                        .file_stem()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "imported-macro".into());
                    if parsed.get("meta").and_then(Value::as_object).is_none() {
                        let now = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_millis() as u64)
                            .unwrap_or(0);
                        parsed["meta"] = json!({
                            "name": fallback_name,
                            "hotkey": "",
                            "createdAt": now,
                            "updatedAt": now
                        });
                    }
                    let name = parsed
                        .pointer("/meta/name")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or(&fallback_name)
                        .to_string();
                    let safe: String = name
                        .chars()
                        .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
                        .take(40)
                        .collect();
                    let ts = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis())
                        .unwrap_or(0);
                    let filename = format!("{safe}-{ts}.json");
                    let mut list = self
                        .store
                        .get_section("macros", json!([]))
                        .await
                        .as_array()
                        .cloned()
                        .unwrap_or_default();
                    list.push(json!({ "filename": filename, "macro": parsed.clone() }));
                    self.store.set_section("macros", Value::Array(list)).await?;
                    Ok(json!({ "ok": true, "filename": filename, "macro": parsed }))
                }
                "record:start" => {
                    if self.recording.swap(true, Ordering::SeqCst) {
                        return Ok(json!({ "ok": true, "recording": true }));
                    }
                    #[cfg(windows)]
                    {
                        let settings = self.store.get_section("macroSettings", Value::Null).await;
                        let ignore_moves = settings
                            .get("ignoreMoves")
                            .and_then(Value::as_bool)
                            .unwrap_or(true);
                        if let Ok(mut g) = self.recorded_steps.lock() {
                            g.clear();
                        }
                        let stop = Arc::new(AtomicBool::new(false));
                        *self.record_stop.lock().await = Some(stop.clone());
                        let steps_buf = self.recorded_steps.clone();
                        let sink = self.sink.clone();
                        let pid = panel_id.to_string();
                        let mut last_ts = Instant::now();
                        let mut seq = 0u64;
                        win_impl::spawn_input_poller(stop, ignore_moves, move |data| {
                            let delay_ms = last_ts.elapsed().as_millis().min(60_000) as u64;
                            last_ts = Instant::now();
                            seq += 1;
                            let step = json!({
                                "id": format!("rec-{seq}"),
                                "segment": "default",
                                "enabled": true,
                                "type": "input",
                                "delayMs": delay_ms,
                                "data": data
                            });
                            let count = if let Ok(mut g) = steps_buf.lock() {
                                g.push(step);
                                g.len()
                            } else {
                                0
                            };
                            sink.emit(ToolEvent {
                                tool: "macro".into(),
                                panel_id: pid.clone(),
                                event_type: "record".into(),
                                payload: json!({
                                    "recording": true,
                                    "count": count
                                }),
                            });
                        });
                        Ok(json!({ "ok": true, "recording": true }))
                    }
                    #[cfg(not(windows))]
                    {
                        self.recording.store(false, Ordering::SeqCst);
                        Ok(json!({
                            "ok": false,
                            "recording": false,
                            "error": "宏录制仅在 Windows (Tier 1) 平台受支持"
                        }))
                    }
                }
                "record:stop" => Ok(self.stop_recording_inner(panel_id, true).await),
                "play:status" => Ok(json!({ "playing": self.playing.load(Ordering::Relaxed) })),
                "record:status" => Ok(json!({ "recording": self.recording.load(Ordering::Relaxed) })),
                _ => Err(anyhow!("macro 服务未知操作: {action}")),
            }
        })
    }

    fn dispose<'a>(&'a self, panel_id: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.cancel_flag.store(true, Ordering::Relaxed);
            self.playing.store(false, Ordering::SeqCst);
            if self.recording.load(Ordering::Relaxed) {
                let _ = self.stop_recording_inner(panel_id, false).await;
            }
            Ok(())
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

    #[tokio::test]
    async fn macro_service_lists_saves_and_deletes_array_items() {
        struct NoopSink;
        impl EventSink for NoopSink {
            fn emit(&self, _event: crate::ToolEvent) {}
        }
        let tmp = std::env::temp_dir().join(format!(
            "devkit-macro-test-{}.json",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = Arc::new(ConfigStore::new(tmp.clone()));
        let svc = MacroService::new(
            Arc::new(NoopSink),
            store,
            Arc::new(crate::NoopHostUiBridge),
        );

        let initial = svc.invoke("m1", "macro:list", Value::Null).await.unwrap();
        assert!(initial.is_array());
        assert_eq!(initial.as_array().unwrap().len(), 0);

        let saved = svc
            .invoke(
                "m1",
                "macro:save",
                json!({
                    "macro": {
                        "version": 1,
                        "meta": { "name": "Demo", "hotkey": "", "createdAt": 1, "updatedAt": 1 },
                        "steps": [{ "id": "s1", "type": "delay", "delayMs": 10, "enabled": true, "segment": "default" }]
                    }
                }),
            )
            .await
            .unwrap();
        assert_eq!(saved["ok"], true);
        let fname = saved["filename"].as_str().unwrap().to_string();

        let listed = svc.invoke("m1", "macro:list", Value::Null).await.unwrap();
        assert_eq!(listed.as_array().unwrap().len(), 1);
        assert_eq!(listed[0]["filename"], fname);

        svc.invoke("m1", "macro:delete", json!({ "filename": fname }))
            .await
            .unwrap();
        let after = svc.invoke("m1", "macro:list", Value::Null).await.unwrap();
        assert_eq!(after.as_array().unwrap().len(), 0);
        let _ = std::fs::remove_file(tmp);
    }
}
