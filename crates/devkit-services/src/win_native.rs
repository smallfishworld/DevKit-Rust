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
    MouseMove {
        x: i32,
        y: i32,
    },
    MouseDown {
        x: i32,
        y: i32,
        button: String,
    },
    MouseUp {
        x: i32,
        y: i32,
        button: String,
    },
    MouseClick {
        x: i32,
        y: i32,
        button: String,
    },
    MouseWheel {
        x: i32,
        y: i32,
        delta: i32,
    },
    Text {
        text: String,
    },
    WaitColor {
        x: i32,
        y: i32,
        target: RgbColor,
        tolerance: u8,
        mode: String,
        timeout_ms: u64,
    },
}

pub trait MacroPerformer: Send + Sync {
    fn key_down(&self, vk: u16);
    fn key_up(&self, vk: u16);
    fn mouse_move(&self, x: i32, y: i32);
    fn mouse_down(&self, x: i32, y: i32, button: &str);
    fn mouse_up(&self, x: i32, y: i32, button: &str);
    fn mouse_click(&self, x: i32, y: i32, button: &str);
    fn mouse_wheel(&self, x: i32, y: i32, delta: i32);
    fn inject_text(&self, text: &str);
    fn sample_pixel(&self, x: i32, y: i32) -> Result<RgbColor>;
}

async fn cancellable_sleep(ms: u64, cancel: &AtomicBool) -> Result<()> {
    if ms == 0 {
        return Ok(());
    }
    let deadline = Instant::now() + Duration::from_millis(ms.min(60_000));
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(anyhow!("宏回放已被紧急停止"));
        }
        let remain = deadline.saturating_duration_since(Instant::now());
        if remain.is_zero() {
            return Ok(());
        }
        tokio::time::sleep(remain.min(Duration::from_millis(20))).await;
    }
}

/// 跨平台可测桌面宏回放引擎：支持倍速、有限/无限循环、精确键鼠按下/移动/抬起/滚轮、等待像素出现/消失及急停防卡键释放
pub async fn run_macro_steps_with_progress<F>(
    steps: &[MacroStep],
    loops: u32,
    speed: f64,
    cancel: Arc<AtomicBool>,
    performer: &dyn MacroPerformer,
    mut on_progress: F,
) -> Result<(Vec<u16>, Vec<String>)>
where
    F: FnMut(u32, u32, usize, usize),
{
    let factor = speed.clamp(0.1, 10.0);
    let mut tracker = PressedStateTracker::default();
    let mut last_mouse = (0i32, 0i32);
    let infinite = loops == 0;
    let total_steps = steps.len();

    let outcome: Result<()> = async {
        let mut loop_no: u32 = 0;
        loop {
            if !infinite && loop_no >= loops {
                break;
            }
            loop_no = loop_no.saturating_add(1);
            for (idx, step) in steps.iter().enumerate() {
                if cancel.load(Ordering::Relaxed) {
                    return Err(anyhow!("宏回放已被紧急停止"));
                }
                on_progress(loop_no, loops, idx, total_steps);
                match step {
                    MacroStep::Delay { ms } => {
                        let scaled = ((*ms as f64) / factor).round() as u64;
                        cancellable_sleep(scaled, &cancel).await?;
                    }
                    MacroStep::KeyDown { vk } => {
                        tracker.key_down(*vk);
                        performer.key_down(*vk);
                    }
                    MacroStep::KeyUp { vk } => {
                        tracker.key_up(*vk);
                        performer.key_up(*vk);
                    }
                    MacroStep::MouseMove { x, y } => {
                        last_mouse = (*x, *y);
                        performer.mouse_move(*x, *y);
                    }
                    MacroStep::MouseDown { x, y, button } => {
                        last_mouse = (*x, *y);
                        tracker.mouse_down(button);
                        performer.mouse_down(*x, *y, button);
                    }
                    MacroStep::MouseUp { x, y, button } => {
                        last_mouse = (*x, *y);
                        tracker.mouse_up(button);
                        performer.mouse_up(*x, *y, button);
                    }
                    MacroStep::MouseClick { x, y, button } => {
                        last_mouse = (*x, *y);
                        tracker.mouse_down(button);
                        performer.mouse_click(*x, *y, button);
                        tracker.mouse_up(button);
                    }
                    MacroStep::MouseWheel { x, y, delta } => {
                        last_mouse = (*x, *y);
                        performer.mouse_wheel(*x, *y, *delta);
                    }
                    MacroStep::Text { text } => {
                        performer.inject_text(text);
                    }
                    MacroStep::WaitColor {
                        x,
                        y,
                        target,
                        tolerance,
                        mode,
                        timeout_ms,
                    } => {
                        let start = Instant::now();
                        let limit = Duration::from_millis((*timeout_ms).clamp(10, 300_000));
                        let expect_appear = mode != "disappear";
                        loop {
                            if cancel.load(Ordering::Relaxed) {
                                return Err(anyhow!("等待颜色期间被紧急停止"));
                            }
                            let cur = performer.sample_pixel(*x, *y)?;
                            let matched = cur.within_tolerance(*target, *tolerance);
                            if (expect_appear && matched) || (!expect_appear && !matched) {
                                break;
                            }
                            if start.elapsed() >= limit {
                                return Err(anyhow!(
                                    "等待坐标 ({x}, {y}) 颜色 {} {}超时（{}ms）",
                                    target.to_hex(),
                                    if expect_appear { "出现" } else { "消失" },
                                    timeout_ms
                                ));
                            }
                            tokio::time::sleep(Duration::from_millis(20)).await;
                        }
                    }
                }
            }
            on_progress(loop_no, loops, total_steps, total_steps);
        }
        Ok(())
    }
    .await;

    // 无论正常完成、超时或急停，全部释放仍处于按下态的按键与鼠标，杜绝卡键/卡鼠标
    let (released_keys, released_buttons) = tracker.drain_all();
    for vk in &released_keys {
        performer.key_up(*vk);
    }
    for btn in &released_buttons {
        performer.mouse_up(last_mouse.0, last_mouse.1, btn);
    }

    outcome.map(|_| (released_keys, released_buttons))
}

pub async fn run_macro_steps(
    steps: &[MacroStep],
    loops: u32,
    speed: f64,
    cancel: Arc<AtomicBool>,
    performer: &dyn MacroPerformer,
) -> Result<(Vec<u16>, Vec<String>)> {
    run_macro_steps_with_progress(steps, loops, speed, cancel, performer, |_, _, _, _| {}).await
}

#[cfg(windows)]
mod win_impl {
    use super::{MacroPerformer, RgbColor};
    use anyhow::{anyhow, Result};
    use std::cell::RefCell;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use windows::core::{w, PCWSTR};
    use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW, CreatePen,
        CreateSolidBrush, DeleteDC, DeleteObject, DrawTextW, EndPaint, FillRect, FrameRect, GetDC,
        GetPixel, InvalidateRect, LineTo, MoveToEx, ReleaseDC, SelectObject, SetBkMode,
        SetStretchBltMode, SetTextColor, StretchBlt, COLORONCOLOR, DT_LEFT, DT_SINGLELINE,
        DT_VCENTER, FONT_CHARSET, FONT_CLIP_PRECISION, FONT_OUTPUT_PRECISION, FONT_QUALITY,
        HBITMAP, HDC, HGDIOBJ, PAINTSTRUCT, PS_SOLID, SRCCOPY, TRANSPARENT,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, MapVirtualKeyW, ReleaseCapture, SendInput, SetCapture, INPUT, INPUT_0,
        INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP,
        KEYEVENTF_UNICODE, MAPVK_VK_TO_VSC, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN,
        MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
        MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL,
        MOUSEINPUT, VIRTUAL_KEY,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
        GetCursorPos, GetMessageW, GetSystemMetrics, KillTimer, LoadCursorW, MoveWindow,
        PostQuitMessage, PostThreadMessageW, RegisterClassW, SetCursor, SetForegroundWindow,
        SetLayeredWindowAttributes, SetTimer, SetWindowsHookExW, ShowWindow, TranslateMessage,
        UnhookWindowsHookEx, HCURSOR, HHOOK, IDC_CROSS, KBDLLHOOKSTRUCT, LWA_ALPHA, MSG,
        MSLLHOOKSTRUCT, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN, SW_HIDE, SW_SHOWNA, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_ERASEBKGND,
        WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP,
        WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_PAINT, WM_QUIT, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETCURSOR,
        WM_SYSKEYDOWN, WM_SYSKEYUP, WM_TIMER, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
        WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP, WS_VISIBLE,
    };
    use windows::Win32::System::Threading::GetCurrentThreadId;

    pub fn input_struct_size() -> usize {
        std::mem::size_of::<INPUT>()
    }

    fn is_extended_vk(vk: u16) -> bool {
        matches!(
            vk,
            0x13 // VK_PAUSE
                | 0x21..=0x28 // PgUp/PgDn/End/Home/Left/Up/Right/Down
                | 0x2C // VK_SNAPSHOT
                | 0x2D // VK_INSERT
                | 0x2E // VK_DELETE
                | 0x5B..=0x5D // LWin/RWin/Apps
                | 0x6F // VK_DIVIDE
                | 0x90 // VK_NUMLOCK
                | 0xA3 // VK_RCONTROL
                | 0xA5 // VK_RMENU
        )
    }

    fn normalize_virtual_point(x: i32, y: i32) -> (i32, i32) {
        unsafe {
            let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(2);
            let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(2);
            let denom_x = i64::from(vw - 1);
            let denom_y = i64::from(vh - 1);
            let ax = ((i64::from(x - vx) * 65535 + denom_x / 2) / denom_x).clamp(0, 65535) as i32;
            let ay = ((i64::from(y - vy) * 65535 + denom_y / 2) / denom_y).clamp(0, 65535) as i32;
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

    pub fn is_vk_down(vk: i32) -> bool {
        unsafe { (GetAsyncKeyState(vk) as u16 & 0x8000) != 0 }
    }

    pub fn wait_lbutton_release(max_ms: u64) {
        let start = std::time::Instant::now();
        while is_vk_down(0x01) && start.elapsed().as_millis() < u128::from(max_ms) {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    // ---------- 原生 Win32 交互式全屏红色十字线 + 15×15 实时放大镜取色器（对齐原版 DevKit） ----------
    struct PickerState {
        overlay: HWND,
        hud: HWND,
        cross_x: HWND,
        cross_y: HWND,
        snap_dc: HDC,
        snap_bmp: HBITMAP,
        snap_old_bmp: HGDIOBJ,
        cross_cursor: HCURSOR,
        cur_x: i32,
        cur_y: i32,
        cur_color: RgbColor,
        result: Option<(i32, i32, RgbColor)>,
        vx: i32,
        vy: i32,
        vw: i32,
        vh: i32,
    }

    thread_local! {
        static PICKER_STATE: RefCell<Option<PickerState>> = const { RefCell::new(None) };
    }

    const MAG_GRID: i32 = 15;
    const MAG_HALF: i32 = MAG_GRID / 2;
    const MAG_CELL: i32 = 12;
    const MAG_SIZE: i32 = MAG_GRID * MAG_CELL; // 180px
    const HUD_PAD: i32 = 8;
    const HUD_W: i32 = MAG_SIZE + HUD_PAD * 2; // 196px
    const HUD_H: i32 = HUD_PAD + MAG_SIZE + 8 + 64; // 260px
    const PICK_TIMER_ID: usize = 1;
    // 原版 DevKit 标志性红色十字线 #ff3b30（COLORREF 为 BGR：0x00303BFF）
    const CROSSHAIR_COLORREF: COLORREF = COLORREF(0x0030_3BFF);

    fn sample_from_snap_dc(snap_dc: HDC, x: i32, y: i32, vx: i32, vy: i32, vw: i32, vh: i32) -> RgbColor {
        let sx = (x - vx).clamp(0, vw - 1);
        let sy = (y - vy).clamp(0, vh - 1);
        let raw = unsafe { GetPixel(snap_dc, sx, sy) }.0;
        RgbColor {
            r: (raw & 0xFF) as u8,
            g: ((raw >> 8) & 0xFF) as u8,
            b: ((raw >> 16) & 0xFF) as u8,
        }
    }

    fn compute_hud_pos(pt_x: i32, pt_y: i32, vx: i32, vy: i32, vw: i32, vh: i32) -> (i32, i32) {
        let mut hx = pt_x + 24;
        let mut hy = pt_y + 24;
        if hx + HUD_W > vx + vw {
            hx = pt_x - HUD_W - 20;
        }
        if hy + HUD_H > vy + vh {
            hy = pt_y - HUD_H - 20;
        }
        (hx.max(vx), hy.max(vy))
    }

    fn update_picker_cursor() {
        let mut pt = POINT::default();
        if unsafe { GetCursorPos(&mut pt) }.is_err() {
            return;
        }
        PICKER_STATE.with(|cell| {
            if let Some(st) = cell.borrow_mut().as_mut() {
                let moved = st.cur_x != pt.x || st.cur_y != pt.y;
                if !moved {
                    return;
                }
                st.cur_x = pt.x;
                st.cur_y = pt.y;
                st.cur_color = sample_from_snap_dc(st.snap_dc, pt.x, pt.y, st.vx, st.vy, st.vw, st.vh);
                let (hx, hy) = compute_hud_pos(pt.x, pt.y, st.vx, st.vy, st.vw, st.vh);
                unsafe {
                    let _ = MoveWindow(st.cross_x, st.vx, pt.y, st.vw, 1, true);
                    let _ = MoveWindow(st.cross_y, pt.x, st.vy, 1, st.vh, true);
                    let _ = MoveWindow(st.hud, hx, hy, HUD_W, HUD_H, true);
                    let _ = InvalidateRect(Some(st.hud), None, false);
                }
            }
        });
    }

    unsafe extern "system" fn cross_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg == WM_ERASEBKGND {
            return LRESULT(1);
        }
        if msg == WM_PAINT {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let brush = CreateSolidBrush(CROSSHAIR_COLORREF);
            let _ = FillRect(hdc, &ps.rcPaint, brush);
            let _ = DeleteObject(brush.into());
            let _ = EndPaint(hwnd, &ps);
            return LRESULT(0);
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    unsafe extern "system" fn overlay_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_SETCURSOR => {
                PICKER_STATE.with(|cell| {
                    if let Some(st) = cell.borrow().as_ref() {
                        SetCursor(Some(st.cross_cursor));
                    }
                });
                LRESULT(1)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let _ = BeginPaint(hwnd, &mut ps);
                let _ = EndPaint(hwnd, &mut ps);
                LRESULT(0)
            }
            WM_MOUSEMOVE => {
                PICKER_STATE.with(|cell| {
                    if let Some(st) = cell.borrow().as_ref() {
                        SetCursor(Some(st.cross_cursor));
                    }
                });
                update_picker_cursor();
                LRESULT(0)
            }
            WM_TIMER => {
                update_picker_cursor();
                LRESULT(0)
            }
            WM_LBUTTONDOWN => {
                let mut pt = POINT::default();
                let _ = GetCursorPos(&mut pt);
                PICKER_STATE.with(|cell| {
                    if let Some(st) = cell.borrow_mut().as_mut() {
                        let exact = sample_from_snap_dc(
                            st.snap_dc, pt.x, pt.y, st.vx, st.vy, st.vw, st.vh,
                        );
                        let _ = ShowWindow(st.cross_x, SW_HIDE);
                        let _ = ShowWindow(st.cross_y, SW_HIDE);
                        let _ = ShowWindow(st.hud, SW_HIDE);
                        let _ = ShowWindow(st.overlay, SW_HIDE);
                        st.result = Some((pt.x, pt.y, exact));
                    }
                });
                PostQuitMessage(0);
                LRESULT(0)
            }
            WM_RBUTTONDOWN => {
                PICKER_STATE.with(|cell| {
                    if let Some(st) = cell.borrow_mut().as_mut() {
                        st.result = None;
                    }
                });
                PostQuitMessage(0);
                LRESULT(0)
            }
            WM_KEYDOWN => {
                if wparam.0 == 0x1B {
                    PICKER_STATE.with(|cell| {
                        if let Some(st) = cell.borrow_mut().as_mut() {
                            st.result = None;
                        }
                    });
                    PostQuitMessage(0);
                }
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    unsafe extern "system" fn hud_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg == WM_ERASEBKGND {
            return LRESULT(1);
        }
        if msg == WM_SETCURSOR {
            PICKER_STATE.with(|cell| {
                if let Some(st) = cell.borrow().as_ref() {
                    SetCursor(Some(st.cross_cursor));
                }
            });
            return LRESULT(1);
        }
        if msg == WM_PAINT {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let snapshot_info = PICKER_STATE.with(|cell| {
                cell.borrow().as_ref().map(|s| {
                    (s.cur_x, s.cur_y, s.cur_color, s.snap_dc, s.vx, s.vy)
                })
            });
            let Some((cx, cy, color, snap_dc, vx, vy)) = snapshot_info else {
                let _ = EndPaint(hwnd, &ps);
                return LRESULT(0);
            };

            // 双缓冲离屏绘制，杜绝移动闪烁
            let mem_dc = CreateCompatibleDC(Some(hdc));
            let mem_bmp = CreateCompatibleBitmap(hdc, HUD_W, HUD_H);
            let old_bmp = SelectObject(mem_dc, mem_bmp.into());

            // 1. 深色面板底 + 主题描边
            let bg = CreateSolidBrush(COLORREF(0x0022_1B16));
            let border = CreateSolidBrush(COLORREF(0x00F6_823B));
            let full = RECT {
                left: 0,
                top: 0,
                right: HUD_W,
                bottom: HUD_H,
            };
            let _ = FillRect(mem_dc, &full, bg);
            let _ = FrameRect(mem_dc, &full, border);
            let _ = DeleteObject(bg.into());
            let _ = DeleteObject(border.into());

            // 2. 从预抓取的纯净屏幕快照直接 12× 最近邻放大 15×15 区域（不受十字线干扰、极速无闪烁）
            let _ = SetStretchBltMode(mem_dc, COLORONCOLOR);
            let _ = StretchBlt(
                mem_dc,
                HUD_PAD,
                HUD_PAD,
                MAG_SIZE,
                MAG_SIZE,
                Some(snap_dc),
                cx - vx - MAG_HALF,
                cy - vy - MAG_HALF,
                MAG_GRID,
                MAG_GRID,
                SRCCOPY,
            );

            // 3. 像素网格线（1px 淡灰）
            let grid_pen = CreatePen(PS_SOLID, 1, COLORREF(0x0034_2C26));
            let old_pen = SelectObject(mem_dc, grid_pen.into());
            for i in 1..MAG_GRID {
                let x = HUD_PAD + i * MAG_CELL;
                let y = HUD_PAD + i * MAG_CELL;
                let _ = MoveToEx(mem_dc, x, HUD_PAD, None);
                let _ = LineTo(mem_dc, x, HUD_PAD + MAG_SIZE);
                let _ = MoveToEx(mem_dc, HUD_PAD, y, None);
                let _ = LineTo(mem_dc, HUD_PAD + MAG_SIZE, y);
            }
            SelectObject(mem_dc, old_pen);
            let _ = DeleteObject(grid_pen.into());

            // 放大镜外框
            let mag_frame = CreateSolidBrush(COLORREF(0x004A_3F36));
            let mag_rc = RECT {
                left: HUD_PAD - 1,
                top: HUD_PAD - 1,
                right: HUD_PAD + MAG_SIZE + 1,
                bottom: HUD_PAD + MAG_SIZE + 1,
            };
            let _ = FrameRect(mem_dc, &mag_rc, mag_frame);
            let _ = DeleteObject(mag_frame.into());

            // 4. 中心目标像素红色高亮框（对齐原版 DevKit #ff3b30 风格）
            let cx0 = HUD_PAD + MAG_HALF * MAG_CELL;
            let cy0 = HUD_PAD + MAG_HALF * MAG_CELL;
            let outer_reticle = CreateSolidBrush(COLORREF(0x00FF_FFFF));
            let inner_reticle = CreateSolidBrush(CROSSHAIR_COLORREF);
            let outer_rc = RECT {
                left: cx0 - 1,
                top: cy0 - 1,
                right: cx0 + MAG_CELL + 1,
                bottom: cy0 + MAG_CELL + 1,
            };
            let inner_rc = RECT {
                left: cx0,
                top: cy0,
                right: cx0 + MAG_CELL,
                bottom: cy0 + MAG_CELL,
            };
            let _ = FrameRect(mem_dc, &outer_rc, outer_reticle);
            let _ = FrameRect(mem_dc, &inner_rc, inner_reticle);
            let _ = DeleteObject(outer_reticle.into());
            let _ = DeleteObject(inner_reticle.into());

            // 5. 底部信息栏：色块 + HEX / RGB / 坐标
            let info_top = HUD_PAD + MAG_SIZE + 8;
            let swatch_color =
                COLORREF(u32::from(color.r) | (u32::from(color.g) << 8) | (u32::from(color.b) << 16));
            let swatch_brush = CreateSolidBrush(swatch_color);
            let swatch_border = CreateSolidBrush(COLORREF(0x00E6_EDF3));
            let swatch_rc = RECT {
                left: HUD_PAD,
                top: info_top + 4,
                right: HUD_PAD + 34,
                bottom: info_top + 38,
            };
            let _ = FillRect(mem_dc, &swatch_rc, swatch_brush);
            let _ = FrameRect(mem_dc, &swatch_rc, swatch_border);
            let _ = DeleteObject(swatch_brush.into());
            let _ = DeleteObject(swatch_border.into());

            let font_bold = CreateFontW(
                -14,
                0,
                0,
                0,
                700,
                0,
                0,
                0,
                FONT_CHARSET(1),
                FONT_OUTPUT_PRECISION(0),
                FONT_CLIP_PRECISION(0),
                FONT_QUALITY(5),
                0,
                w!("Consolas"),
            );
            let font_sub = CreateFontW(
                -11,
                0,
                0,
                0,
                400,
                0,
                0,
                0,
                FONT_CHARSET(1),
                FONT_OUTPUT_PRECISION(0),
                FONT_CLIP_PRECISION(0),
                FONT_QUALITY(5),
                0,
                w!("Consolas"),
            );
            SetBkMode(mem_dc, TRANSPARENT);

            let old_font = SelectObject(mem_dc, font_bold.into());
            SetTextColor(mem_dc, COLORREF(0x00FF_FFFF));
            let mut line1_w: Vec<u16> = color.to_hex().encode_utf16().collect();
            let mut rc1 = RECT {
                left: HUD_PAD + 42,
                top: info_top + 2,
                right: HUD_W - HUD_PAD,
                bottom: info_top + 20,
            };
            DrawTextW(mem_dc, &mut line1_w, &mut rc1, DT_LEFT | DT_SINGLELINE | DT_VCENTER);

            SelectObject(mem_dc, font_sub.into());
            SetTextColor(mem_dc, COLORREF(0x00C8_C0B8));
            let line2 = format!("RGB({}, {}, {})", color.r, color.g, color.b);
            let mut line2_w: Vec<u16> = line2.encode_utf16().collect();
            let mut rc2 = RECT {
                left: HUD_PAD + 42,
                top: info_top + 21,
                right: HUD_W - HUD_PAD,
                bottom: info_top + 37,
            };
            DrawTextW(mem_dc, &mut line2_w, &mut rc2, DT_LEFT | DT_SINGLELINE | DT_VCENTER);

            SetTextColor(mem_dc, COLORREF(0x0094_A3B8));
            let line3 = format!("({cx}, {cy})  LClick / Esc");
            let mut line3_w: Vec<u16> = line3.encode_utf16().collect();
            let mut rc3 = RECT {
                left: HUD_PAD,
                top: info_top + 42,
                right: HUD_W - HUD_PAD,
                bottom: HUD_H - 4,
            };
            DrawTextW(mem_dc, &mut line3_w, &mut rc3, DT_LEFT | DT_SINGLELINE | DT_VCENTER);

            SelectObject(mem_dc, old_font);
            let _ = DeleteObject(font_bold.into());
            let _ = DeleteObject(font_sub.into());

            // 一次性拷贝到窗口 DC
            let _ = BitBlt(hdc, 0, 0, HUD_W, HUD_H, Some(mem_dc), 0, 0, SRCCOPY);
            SelectObject(mem_dc, old_bmp);
            let _ = DeleteObject(mem_bmp.into());
            let _ = DeleteDC(mem_dc);

            let _ = EndPaint(hwnd, &ps);
            return LRESULT(0);
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    pub fn pick_screen_color_interactive() -> Result<Option<(i32, i32, RgbColor)>> {
        // 等待用户点击“屏幕取色”按钮的左键松开，避免瞬间误采按钮像素
        wait_lbutton_release(1500);

        unsafe {
            let hmod = GetModuleHandleW(PCWSTR::null())?;
            let hinst: HINSTANCE = hmod.into();
            let overlay_cls = w!("DevKitColorPickOverlay");
            let hud_cls = w!("DevKitColorPickHud");
            let cross_cls = w!("DevKitColorPickCross");
            let cross_cursor = LoadCursorW(None, IDC_CROSS).unwrap_or_default();

            let wc_overlay = WNDCLASSW {
                lpfnWndProc: Some(overlay_wnd_proc),
                hInstance: hinst,
                hCursor: cross_cursor,
                lpszClassName: overlay_cls,
                ..Default::default()
            };
            let _ = RegisterClassW(&wc_overlay);

            let wc_hud = WNDCLASSW {
                lpfnWndProc: Some(hud_wnd_proc),
                hInstance: hinst,
                hCursor: cross_cursor,
                lpszClassName: hud_cls,
                ..Default::default()
            };
            let _ = RegisterClassW(&wc_hud);

            let wc_cross = WNDCLASSW {
                lpfnWndProc: Some(cross_wnd_proc),
                hInstance: hinst,
                hCursor: cross_cursor,
                lpszClassName: cross_cls,
                ..Default::default()
            };
            let _ = RegisterClassW(&wc_cross);

            let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
            let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);

            // 一次性抓取全虚拟屏纯净快照（十字线与放大镜绝不污染取色像素）
            let screen_dc = GetDC(Some(HWND::default()));
            let snap_dc = CreateCompatibleDC(Some(screen_dc));
            let snap_bmp = CreateCompatibleBitmap(screen_dc, vw, vh);
            let snap_old_bmp = SelectObject(snap_dc, snap_bmp.into());
            let _ = BitBlt(snap_dc, 0, 0, vw, vh, Some(screen_dc), vx, vy, SRCCOPY);
            let _ = ReleaseDC(Some(HWND::default()), screen_dc);

            let cleanup_snap = |dc: HDC, bmp: HBITMAP, old: HGDIOBJ| {
                SelectObject(dc, old);
                let _ = DeleteObject(bmp.into());
                let _ = DeleteDC(dc);
            };

            let overlay = match CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED,
                overlay_cls,
                w!("DevKit Color Picker"),
                WS_POPUP | WS_VISIBLE,
                vx,
                vy,
                vw,
                vh,
                None,
                None,
                Some(hinst),
                None,
            ) {
                Ok(w) => w,
                Err(e) => {
                    cleanup_snap(snap_dc, snap_bmp, snap_old_bmp);
                    return Err(anyhow!("创建取色遮罩窗口失败: {e}"));
                }
            };

            // Alpha = 1/255：肉眼完全透明且可截获鼠标左/右键，防止误点下层程序
            let _ = SetLayeredWindowAttributes(overlay, COLORREF(0), 1, LWA_ALPHA);

            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let initial_color = sample_from_snap_dc(snap_dc, pt.x, pt.y, vx, vy, vw, vh);
            let (hx, hy) = compute_hud_pos(pt.x, pt.y, vx, vy, vw, vh);

            // 全屏 1px 红色水平/垂直十字参考线（对齐原版 DevKit #ff3b30 风格）
            let cross_x = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_LAYERED,
                cross_cls,
                w!("DevKit Cross X"),
                WS_POPUP | WS_VISIBLE,
                vx,
                pt.y,
                vw,
                1,
                None,
                None,
                Some(hinst),
                None,
            )
            .unwrap_or_default();
            let cross_y = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_LAYERED,
                cross_cls,
                w!("DevKit Cross Y"),
                WS_POPUP | WS_VISIBLE,
                pt.x,
                vy,
                1,
                vh,
                None,
                None,
                Some(hinst),
                None,
            )
            .unwrap_or_default();
            let _ = SetLayeredWindowAttributes(cross_x, COLORREF(0), 170, LWA_ALPHA);
            let _ = SetLayeredWindowAttributes(cross_y, COLORREF(0), 170, LWA_ALPHA);

            let hud = match CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE,
                hud_cls,
                w!("DevKit Color HUD"),
                WS_POPUP | WS_VISIBLE,
                hx,
                hy,
                HUD_W,
                HUD_H,
                None,
                None,
                Some(hinst),
                None,
            ) {
                Ok(w) => w,
                Err(e) => {
                    let _ = DestroyWindow(cross_x);
                    let _ = DestroyWindow(cross_y);
                    let _ = DestroyWindow(overlay);
                    cleanup_snap(snap_dc, snap_bmp, snap_old_bmp);
                    return Err(anyhow!("创建取色预览窗失败: {e}"));
                }
            };

            PICKER_STATE.with(|cell| {
                *cell.borrow_mut() = Some(PickerState {
                    overlay,
                    hud,
                    cross_x,
                    cross_y,
                    snap_dc,
                    snap_bmp,
                    snap_old_bmp,
                    cross_cursor,
                    cur_x: pt.x,
                    cur_y: pt.y,
                    cur_color: initial_color,
                    result: None,
                    vx,
                    vy,
                    vw,
                    vh,
                });
            });

            let _ = ShowWindow(cross_x, SW_SHOWNA);
            let _ = ShowWindow(cross_y, SW_SHOWNA);
            let _ = ShowWindow(hud, SW_SHOWNA);
            let _ = SetForegroundWindow(overlay);
            let _ = SetCapture(overlay);
            SetCursor(Some(cross_cursor));
            let _ = InvalidateRect(Some(cross_x), None, false);
            let _ = InvalidateRect(Some(cross_y), None, false);
            let _ = InvalidateRect(Some(hud), None, false);
            SetTimer(Some(overlay), PICK_TIMER_ID, 20, None);

            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            let _ = KillTimer(Some(overlay), PICK_TIMER_ID);
            let _ = ReleaseCapture();
            let _ = DestroyWindow(cross_x);
            let _ = DestroyWindow(cross_y);
            let _ = DestroyWindow(hud);
            let _ = DestroyWindow(overlay);

            let picked = PICKER_STATE.with(|cell| {
                cell.borrow_mut().take().map(|s| {
                    cleanup_snap(s.snap_dc, s.snap_bmp, s.snap_old_bmp);
                    s.result
                })
            });
            Ok(picked.flatten())
        }
    }

    pub fn inject_key_down(vk: u16) -> bool {
        unsafe {
            let scan = MapVirtualKeyW(u32::from(vk), MAPVK_VK_TO_VSC) as u16;
            let mut flags = Default::default();
            if is_extended_vk(vk) {
                flags = KEYEVENTF_EXTENDEDKEY;
            }
            let down = INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(vk),
                        wScan: scan,
                        dwFlags: flags,
                        ..Default::default()
                    },
                },
            };
            SendInput(&[down], std::mem::size_of::<INPUT>() as i32) == 1
        }
    }

    pub fn inject_key_up(vk: u16) -> bool {
        unsafe {
            let scan = MapVirtualKeyW(u32::from(vk), MAPVK_VK_TO_VSC) as u16;
            let mut flags = KEYEVENTF_KEYUP;
            if is_extended_vk(vk) {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            let up = INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(vk),
                        wScan: scan,
                        dwFlags: flags,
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

    pub fn inject_mouse_down(x: i32, y: i32, button: &str) -> bool {
        let (ax, ay) = normalize_virtual_point(x, y);
        let down_flag = match button {
            "right" => MOUSEEVENTF_RIGHTDOWN,
            "middle" => MOUSEEVENTF_MIDDLEDOWN,
            _ => MOUSEEVENTF_LEFTDOWN,
        };
        let inputs = [
            INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: ax,
                        dy: ay,
                        dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                        ..Default::default()
                    },
                },
            },
            INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: ax,
                        dy: ay,
                        dwFlags: down_flag,
                        ..Default::default()
                    },
                },
            },
        ];
        unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) == 2 }
    }

    pub fn inject_mouse_up(x: i32, y: i32, button: &str) -> bool {
        let (ax, ay) = normalize_virtual_point(x, y);
        let up_flag = match button {
            "right" => MOUSEEVENTF_RIGHTUP,
            "middle" => MOUSEEVENTF_MIDDLEUP,
            _ => MOUSEEVENTF_LEFTUP,
        };
        let inputs = [
            INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: ax,
                        dy: ay,
                        dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                        ..Default::default()
                    },
                },
            },
            INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: ax,
                        dy: ay,
                        dwFlags: up_flag,
                        ..Default::default()
                    },
                },
            },
        ];
        unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) == 2 }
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

    pub fn inject_mouse_wheel(x: i32, y: i32, delta: i32) -> bool {
        let (ax, ay) = normalize_virtual_point(x, y);
        let inputs = [
            INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: ax,
                        dy: ay,
                        dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                        ..Default::default()
                    },
                },
            },
            INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        mouseData: delta as u32,
                        dwFlags: MOUSEEVENTF_WHEEL,
                        ..Default::default()
                    },
                },
            },
        ];
        unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) == 2 }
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

    type HookCallback = Box<dyn FnMut(serde_json::Value)>;

    struct HookState {
        ignore_moves: bool,
        last_move: Option<(i32, i32, std::time::Instant)>,
        callback: HookCallback,
    }

    thread_local! {
        static HOOK_STATE: RefCell<Option<HookState>> = const { RefCell::new(None) };
    }

    unsafe extern "system" fn ll_keyboard_proc(
        code: i32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if code >= 0 {
            let msg = wparam.0 as u32;
            let down = match msg {
                WM_KEYDOWN | WM_SYSKEYDOWN => Some(true),
                WM_KEYUP | WM_SYSKEYUP => Some(false),
                _ => None,
            };
            if let Some(is_down) = down {
                let kb = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
                let raw_vk = kb.vkCode as u16;
                // 合并左右修饰键到通用 VK，避免重复与不对称
                let vk = match raw_vk {
                    0xA0 | 0xA1 => 0x10,
                    0xA2 | 0xA3 => 0x11,
                    0xA4 | 0xA5 => 0x12,
                    other => other,
                };
                let ctrl = is_vk_down(0x11);
                let alt = is_vk_down(0x12);
                let shift = is_vk_down(0x10);
                let meta = is_vk_down(0x5B) || is_vk_down(0x5C);
                HOOK_STATE.with(|cell| {
                    if let Some(st) = cell.borrow_mut().as_mut() {
                        (st.callback)(serde_json::json!({
                            "kind": "key",
                            "vk": vk,
                            "down": is_down,
                            "ctrl": ctrl,
                            "alt": alt,
                            "shift": shift,
                            "meta": meta
                        }));
                    }
                });
            }
        }
        CallNextHookEx(None, code, wparam, lparam)
    }

    unsafe extern "system" fn ll_mouse_proc(
        code: i32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if code >= 0 {
            let msg = wparam.0 as u32;
            let ms = &*(lparam.0 as *const MSLLHOOKSTRUCT);
            let x = ms.pt.x;
            let y = ms.pt.y;
            HOOK_STATE.with(|cell| {
                if let Some(st) = cell.borrow_mut().as_mut() {
                    match msg {
                        WM_LBUTTONDOWN => (st.callback)(serde_json::json!({
                            "kind": "mouse", "action": "down", "button": "left", "x": x, "y": y
                        })),
                        WM_LBUTTONUP => (st.callback)(serde_json::json!({
                            "kind": "mouse", "action": "up", "button": "left", "x": x, "y": y
                        })),
                        WM_RBUTTONDOWN => (st.callback)(serde_json::json!({
                            "kind": "mouse", "action": "down", "button": "right", "x": x, "y": y
                        })),
                        WM_RBUTTONUP => (st.callback)(serde_json::json!({
                            "kind": "mouse", "action": "up", "button": "right", "x": x, "y": y
                        })),
                        WM_MBUTTONDOWN => (st.callback)(serde_json::json!({
                            "kind": "mouse", "action": "down", "button": "middle", "x": x, "y": y
                        })),
                        WM_MBUTTONUP => (st.callback)(serde_json::json!({
                            "kind": "mouse", "action": "up", "button": "middle", "x": x, "y": y
                        })),
                        WM_MOUSEWHEEL => {
                            let delta = ((ms.mouseData >> 16) as i16) as i32;
                            if delta != 0 {
                                (st.callback)(serde_json::json!({
                                    "kind": "wheel", "x": x, "y": y, "delta": delta
                                }));
                            }
                        }
                        WM_MOUSEMOVE if !st.ignore_moves => {
                            let now = std::time::Instant::now();
                            let emit = match st.last_move {
                                Some((lx, ly, lt)) => {
                                    (lx != x || ly != y) && lt.elapsed().as_millis() >= 16
                                }
                                None => true,
                            };
                            if emit {
                                st.last_move = Some((x, y, now));
                                (st.callback)(serde_json::json!({
                                    "kind": "mouse", "action": "move", "button": "left", "x": x, "y": y
                                }));
                            }
                        }
                        _ => {}
                    }
                }
            });
        }
        CallNextHookEx(None, code, wparam, lparam)
    }

    /// 使用原生 Win32 低级键鼠钩子（WH_KEYBOARD_LL + WH_MOUSE_LL）零漏帧捕获真实键鼠与滚轮事件
    pub fn spawn_input_poller<F>(
        stop: Arc<AtomicBool>,
        ignore_moves: bool,
        on_event: F,
    ) where
        F: FnMut(serde_json::Value) + Send + 'static,
    {
        std::thread::spawn(move || {
            // 等待点击“开始录制”按钮的鼠标左键松开，避免第一步录进多余的左键抬起
            wait_lbutton_release(1000);
            if stop.load(Ordering::Relaxed) {
                return;
            }
            let tid = unsafe { GetCurrentThreadId() };
            let stop_watcher = stop.clone();
            std::thread::spawn(move || {
                while !stop_watcher.load(Ordering::Relaxed) {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                unsafe {
                    let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
                }
            });

            HOOK_STATE.with(|cell| {
                *cell.borrow_mut() = Some(HookState {
                    ignore_moves,
                    last_move: None,
                    callback: Box::new(on_event),
                });
            });

            unsafe {
                let hmod = GetModuleHandleW(PCWSTR::null()).ok().map(HINSTANCE::from);
                let kb_hook: Option<HHOOK> =
                    SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_keyboard_proc), hmod, 0).ok();
                let ms_hook: Option<HHOOK> =
                    SetWindowsHookExW(WH_MOUSE_LL, Some(ll_mouse_proc), hmod, 0).ok();

                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }

                if let Some(h) = kb_hook {
                    let _ = UnhookWindowsHookEx(h);
                }
                if let Some(h) = ms_hook {
                    let _ = UnhookWindowsHookEx(h);
                }
            }

            HOOK_STATE.with(|cell| {
                *cell.borrow_mut() = None;
            });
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
        fn mouse_move(&self, x: i32, y: i32) {
            let _ = inject_mouse_move(x, y);
        }
        fn mouse_down(&self, x: i32, y: i32, button: &str) {
            let _ = inject_mouse_down(x, y, button);
        }
        fn mouse_up(&self, x: i32, y: i32, button: &str) {
            let _ = inject_mouse_up(x, y, button);
        }
        fn mouse_click(&self, x: i32, y: i32, button: &str) {
            let _ = inject_mouse_click(x, y, button);
        }
        fn mouse_wheel(&self, x: i32, y: i32, delta: i32) {
            let _ = inject_mouse_wheel(x, y, delta);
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
                        let picked =
                            tokio::task::spawn_blocking(win_impl::pick_screen_color_interactive)
                                .await
                                .map_err(|e| anyhow!("取色线程异常: {e}"))??;
                        if let Some((x, y, c)) = picked {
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
                        } else {
                            Ok(Value::Null)
                        }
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

/// 将前端宏步骤完整转换为回放引擎步骤：严格保留每一步前置 `delayMs`，完整还原键鼠按下/移动/抬起/滚轮与颜色等待模式
pub fn convert_frontend_steps(raw_steps: &[Value]) -> Vec<MacroStep> {
    let mut out = Vec::new();
    for s in raw_steps {
        if !s.get("enabled").and_then(Value::as_bool).unwrap_or(true) {
            continue;
        }
        let step_type = s.get("type").and_then(Value::as_str).unwrap_or("");
        let delay_ms = s.get("delayMs").and_then(Value::as_u64).unwrap_or(0);

        if step_type == "delay" {
            out.push(MacroStep::Delay { ms: delay_ms });
            continue;
        }

        if delay_ms > 0 {
            out.push(MacroStep::Delay { ms: delay_ms });
        }

        match step_type {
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
                    let mode = w
                        .get("mode")
                        .and_then(Value::as_str)
                        .unwrap_or("appear")
                        .to_string();
                    let timeout_ms = w.get("timeoutMs").and_then(Value::as_u64).unwrap_or(5000);
                    out.push(MacroStep::WaitColor {
                        x,
                        y,
                        target,
                        tolerance,
                        mode,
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
                            match d.get("action").and_then(Value::as_str).unwrap_or("") {
                                "down" => out.push(MacroStep::MouseDown { x, y, button }),
                                "up" => out.push(MacroStep::MouseUp { x, y, button }),
                                "move" => out.push(MacroStep::MouseMove { x, y }),
                                "click" => out.push(MacroStep::MouseClick { x, y, button }),
                                _ => {}
                            }
                        }
                        "wheel" => {
                            let x = d.get("x").and_then(Value::as_i64).unwrap_or(0) as i32;
                            let y = d.get("y").and_then(Value::as_i64).unwrap_or(0) as i32;
                            let delta = d.get("delta").and_then(Value::as_i64).unwrap_or(-120) as i32;
                            out.push(MacroStep::MouseWheel { x, y, delta });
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

    async fn stop_recording_inner(
        &self,
        panel_id: &str,
        emit_event: bool,
        trim_stop_click: bool,
    ) -> Value {
        if let Some(stop) = self.record_stop.lock().await.take() {
            stop.store(true, Ordering::Relaxed);
        }
        self.recording.store(false, Ordering::SeqCst);
        let mut steps = self
            .recorded_steps
            .lock()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default();

        // 点击 UI「停止录制」按钮时，剔除末尾对应的停止按钮左键点击（down+up 或未配对 down），避免回放误点停止按钮
        if trim_stop_click {
            let is_left = |v: &Value, act: &str| {
                v.pointer("/data/kind").and_then(Value::as_str) == Some("mouse")
                    && v.pointer("/data/button").and_then(Value::as_str) == Some("left")
                    && v.pointer("/data/action").and_then(Value::as_str) == Some(act)
            };
            if steps.len() >= 2
                && is_left(&steps[steps.len() - 1], "up")
                && is_left(&steps[steps.len() - 2], "down")
            {
                steps.pop();
                steps.pop();
            } else if steps.last().is_some_and(|v| is_left(v, "down")) {
                steps.pop();
            }
        }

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
                        let picked =
                            tokio::task::spawn_blocking(win_impl::pick_screen_color_interactive)
                                .await
                                .map_err(|e| anyhow!("取点线程异常: {e}"))??;
                        if let Some((x, y, c)) = picked {
                            Ok(json!({ "x": x, "y": y, "color": c.to_hex() }))
                        } else {
                            Ok(Value::Null)
                        }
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
                                    "loops": loops,
                                    "index": 0,
                                    "total": total
                                }),
                            });
                            let performer = win_impl::Win32MacroPerformer;
                            let sink_prog = sink.clone();
                            let pid_prog = pid.clone();
                            let mut last_emit = Instant::now();
                            let res = run_macro_steps_with_progress(
                                &steps,
                                loops,
                                speed,
                                cancel.clone(),
                                &performer,
                                |cur_loop, total_loops, index, total_len| {
                                    if last_emit.elapsed() >= Duration::from_millis(60)
                                        || index == total_len
                                    {
                                        last_emit = Instant::now();
                                        sink_prog.emit(ToolEvent {
                                            tool: "macro".into(),
                                            panel_id: pid_prog.clone(),
                                            event_type: "play".into(),
                                            payload: json!({
                                                "running": true,
                                                "loop": cur_loop,
                                                "loops": total_loops,
                                                "index": index,
                                                "total": total_len
                                            }),
                                        });
                                    }
                                },
                            )
                            .await;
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
                                    "loops": loops,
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
                        let mut last_ts: Option<Instant> = None;
                        let mut seq = 0u64;
                        win_impl::spawn_input_poller(stop, ignore_moves, move |data| {
                            let now = Instant::now();
                            // 第一步不附加等待时间，后续步骤精确记录与上一步的时间间隔
                            let delay_ms = last_ts
                                .map(|prev| prev.elapsed().as_millis().min(60_000) as u64)
                                .unwrap_or(0);
                            last_ts = Some(now);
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
                "record:stop" => {
                    let from_btn = payload
                        .get("fromButton")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    Ok(self.stop_recording_inner(panel_id, true, from_btn).await)
                }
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
                let _ = self.stop_recording_inner(panel_id, false, false).await;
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
        events: StdMutex<Vec<String>>,
        ups: StdMutex<Vec<u16>>,
        mouse_ups: StdMutex<Vec<String>>,
        pixel: RgbColor,
    }
    impl MacroPerformer for MockPerformer {
        fn key_down(&self, vk: u16) {
            self.events.lock().unwrap().push(format!("kd:{vk}"));
        }
        fn key_up(&self, vk: u16) {
            self.events.lock().unwrap().push(format!("ku:{vk}"));
            self.ups.lock().unwrap().push(vk);
        }
        fn mouse_move(&self, x: i32, y: i32) {
            self.events.lock().unwrap().push(format!("mm:{x},{y}"));
        }
        fn mouse_down(&self, x: i32, y: i32, button: &str) {
            self.events
                .lock()
                .unwrap()
                .push(format!("md:{button}@{x},{y}"));
        }
        fn mouse_up(&self, x: i32, y: i32, button: &str) {
            self.events
                .lock()
                .unwrap()
                .push(format!("mu:{button}@{x},{y}"));
            self.mouse_ups.lock().unwrap().push(button.to_string());
        }
        fn mouse_click(&self, x: i32, y: i32, button: &str) {
            self.events
                .lock()
                .unwrap()
                .push(format!("mc:{button}@{x},{y}"));
        }
        fn mouse_wheel(&self, x: i32, y: i32, delta: i32) {
            self.events
                .lock()
                .unwrap()
                .push(format!("mw:{delta}@{x},{y}"));
        }
        fn inject_text(&self, text: &str) {
            self.events.lock().unwrap().push(format!("txt:{text}"));
        }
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
    async fn convert_and_replay_preserves_delays_mouse_drag_and_wheel() {
        let raw = vec![
            json!({
                "enabled": true,
                "type": "input",
                "delayMs": 0,
                "data": { "kind": "mouse", "action": "down", "button": "left", "x": 100, "y": 200 }
            }),
            json!({
                "enabled": true,
                "type": "input",
                "delayMs": 30,
                "data": { "kind": "mouse", "action": "move", "button": "left", "x": 300, "y": 400 }
            }),
            json!({
                "enabled": true,
                "type": "input",
                "delayMs": 20,
                "data": { "kind": "mouse", "action": "up", "button": "left", "x": 300, "y": 400 }
            }),
            json!({
                "enabled": true,
                "type": "input",
                "delayMs": 10,
                "data": { "kind": "wheel", "x": 300, "y": 400, "delta": -120 }
            }),
        ];
        let steps = convert_frontend_steps(&raw);
        let perf = MockPerformer {
            events: StdMutex::new(Vec::new()),
            ups: StdMutex::new(Vec::new()),
            mouse_ups: StdMutex::new(Vec::new()),
            pixel: RgbColor { r: 0, g: 0, b: 0 },
        };
        let t0 = Instant::now();
        run_macro_steps(&steps, 1, 1.0, Arc::new(AtomicBool::new(false)), &perf)
            .await
            .unwrap();
        assert!(t0.elapsed().as_millis() >= 45);
        assert_eq!(
            *perf.events.lock().unwrap(),
            vec![
                "md:left@100,200",
                "mm:300,400",
                "mu:left@300,400",
                "mw:-120@300,400"
            ]
        );
    }

    #[tokio::test]
    async fn macro_runner_waits_color_and_releases_stuck_keys_on_timeout() {
        let perf = MockPerformer {
            events: StdMutex::new(Vec::new()),
            ups: StdMutex::new(Vec::new()),
            mouse_ups: StdMutex::new(Vec::new()),
            pixel: RgbColor { r: 10, g: 20, b: 30 },
        };
        let steps = vec![
            MacroStep::KeyDown { vk: 0x10 },
            MacroStep::MouseDown {
                x: 5,
                y: 5,
                button: "left".into(),
            },
            MacroStep::WaitColor {
                x: 10,
                y: 10,
                target: RgbColor { r: 255, g: 0, b: 0 },
                tolerance: 3,
                mode: "appear".into(),
                timeout_ms: 40,
            },
        ];
        let res = run_macro_steps(&steps, 1, 1.0, Arc::new(AtomicBool::new(false)), &perf).await;
        assert!(res.is_err());
        // 即使等待颜色超时失败，按下的 Shift (0x10) 与鼠标左键也必须被自动释放
        assert_eq!(*perf.ups.lock().unwrap(), vec![0x10]);
        assert_eq!(*perf.mouse_ups.lock().unwrap(), vec!["left".to_string()]);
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
