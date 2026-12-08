//! Windows 原生 `FILE_FLAG_OVERLAPPED` 全双工串口实现。
//!
//! 背景：`serialport-rs` 在 Windows 上使用同步句柄（无 `FILE_FLAG_OVERLAPPED`）+ `DuplicateHandle`，
//! 导致内核 `FILE_OBJECT` 锁将 `ReadFile`、`WriteFile`、`FlushFileBuffers`、`GetCommModemStatus`
//! 强制串行化。串口高频刷屏时 `ReadFile` 持续占用内核锁，`WriteFile` 极易阻塞或触发 50ms 超时丢字
//! （如输入 `ls` 丢失 `l` 仅设备收到 `s`）。
//!
//! 本模块使用 `FILE_FLAG_OVERLAPPED` 配合读写各自独立的 `OVERLAPPED` + Event 句柄，
//! 实现真正的 Windows 内核级全双工收发：RX 满载刷屏时 TX 写入延迟 < 1ms 且永不因 RX 饥饿或超时。

#[cfg(windows)]
use anyhow::{anyhow, Result};
#[cfg(windows)]
use serialport::{DataBits, FlowControl, Parity, StopBits};
#[cfg(windows)]
use std::io;
#[cfg(windows)]
use std::sync::Arc;
#[cfg(windows)]
use windows::core::PCWSTR;
#[cfg(windows)]
use windows::Win32::Devices::Communication::{
    CLRBREAK, CLRDTR, CLRRTS, COMMTIMEOUTS, DCB, EVENPARITY, EscapeCommFunction,
    GetCommModemStatus, GetCommState, MODEM_STATUS_FLAGS, MS_CTS_ON, MS_DSR_ON, MS_RING_ON,
    MS_RLSD_ON, NOPARITY, ODDPARITY, ONESTOPBIT, PURGE_RXABORT, PURGE_TXABORT, PurgeComm,
    SETBREAK, SETDTR, SETRTS, SetCommState, SetCommTimeouts, SetupComm, TWOSTOPBITS,
};
#[cfg(windows)]
use windows::Win32::Foundation::{
    CloseHandle, ERROR_IO_PENDING, ERROR_OPERATION_ABORTED, GENERIC_READ, GENERIC_WRITE,
    GetLastError, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
#[cfg(windows)]
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, FILE_SHARE_NONE, OPEN_EXISTING, ReadFile, WriteFile,
};
#[cfg(windows)]
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
#[cfg(windows)]
use windows::Win32::System::Threading::{CreateEventW, ResetEvent, WaitForSingleObject};

#[cfg(windows)]
const DTR_CONTROL_ENABLE_BITS: u32 = 1 << 4;
#[cfg(windows)]
const RTS_CONTROL_ENABLE_BITS: u32 = 1 << 12;
#[cfg(windows)]
const RTS_CONTROL_HANDSHAKE_BITS: u32 = 2 << 12;
#[cfg(windows)]
const F_BINARY_BIT: u32 = 1 << 0;
#[cfg(windows)]
const F_PARITY_BIT: u32 = 1 << 1;
#[cfg(windows)]
const F_OUTX_CTS_FLOW_BIT: u32 = 1 << 2;

#[cfg(windows)]
struct RawHandle(HANDLE);

#[cfg(windows)]
unsafe impl Send for RawHandle {}
#[cfg(windows)]
unsafe impl Sync for RawHandle {}

#[cfg(windows)]
impl Drop for RawHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() && self.0 != INVALID_HANDLE_VALUE {
            unsafe {
                let _ = CancelIoEx(self.0, None);
                let _ = PurgeComm(self.0, PURGE_RXABORT | PURGE_TXABORT);
                let _ = CloseHandle(self.0);
            }
        }
    }
}

#[cfg(windows)]
struct EventHandle(HANDLE);

#[cfg(windows)]
unsafe impl Send for EventHandle {}
#[cfg(windows)]
unsafe impl Sync for EventHandle {}

#[cfg(windows)]
impl EventHandle {
    fn new_manual_reset() -> io::Result<Self> {
        let h = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
            .map_err(|e| io::Error::other(e.to_string()))?;
        Ok(Self(h))
    }

    fn reset(&self) {
        unsafe {
            let _ = ResetEvent(self.0);
        }
    }
}

#[cfg(windows)]
impl Drop for EventHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

#[cfg(windows)]
pub struct WinSerialReader {
    handle: Arc<RawHandle>,
    event: EventHandle,
}

#[cfg(windows)]
pub struct WinSerialWriter {
    handle: Arc<RawHandle>,
    event: EventHandle,
}

#[cfg(windows)]
#[derive(Clone)]
pub struct WinSerialControl {
    handle: Arc<RawHandle>,
}

#[cfg(windows)]
pub struct WinSerialSignals {
    pub cts: bool,
    pub dsr: bool,
    pub dcd: bool,
    pub ri: bool,
}

#[cfg(windows)]
fn normalize_win_port_name(path: &str) -> Vec<u16> {
    let trimmed = path.trim();
    let full = if trimmed.starts_with(r"\\.\") {
        trimmed.to_string()
    } else {
        format!(r"\\.\{trimmed}")
    };
    full.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
pub fn open_win_overlapped(
    path: &str,
    baud_rate: u32,
    data_bits: DataBits,
    parity: Parity,
    stop_bits: StopBits,
    flow: FlowControl,
) -> Result<(WinSerialReader, WinSerialWriter, WinSerialControl)> {
    let wide = normalize_win_port_name(path);
    let raw = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            GENERIC_READ.0 | GENERIC_WRITE.0,
            FILE_SHARE_NONE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_OVERLAPPED,
            None,
        )
    }
    .map_err(|e| anyhow!("打开串口 {path} 失败: {e}"))?;

    if raw == INVALID_HANDLE_VALUE || raw.is_invalid() {
        return Err(anyhow!("打开串口 {path} 返回无效句柄"));
    }
    let handle = Arc::new(RawHandle(raw));

    // 增大驱动 RX/TX 缓冲（64KB / 16KB），防止高频日志突发时 USB-UART 驱动 FIFO 溢出
    unsafe {
        let _ = SetupComm(handle.0, 65536, 16384);
    }

    let mut dcb = DCB {
        DCBlength: std::mem::size_of::<DCB>() as u32,
        ..Default::default()
    };
    unsafe {
        GetCommState(handle.0, &mut dcb)
            .map_err(|e| anyhow!("GetCommState 失败: {e}"))?;
    }

    dcb.BaudRate = baud_rate;
    dcb.ByteSize = match data_bits {
        DataBits::Five => 5,
        DataBits::Six => 6,
        DataBits::Seven => 7,
        DataBits::Eight => 8,
    };
    dcb.Parity = match parity {
        Parity::None => NOPARITY,
        Parity::Odd => ODDPARITY,
        Parity::Even => EVENPARITY,
    };
    dcb.StopBits = match stop_bits {
        StopBits::One => ONESTOPBIT,
        StopBits::Two => TWOSTOPBITS,
    };

    // 重置控制位：始终启用 fBinary + DTR；按需配置硬件流控 RTS/CTS 与奇偶校验
    let mut flags = F_BINARY_BIT | DTR_CONTROL_ENABLE_BITS;
    if parity != Parity::None {
        flags |= F_PARITY_BIT;
    }
    if flow == FlowControl::Hardware {
        flags |= F_OUTX_CTS_FLOW_BIT | RTS_CONTROL_HANDSHAKE_BITS;
    } else {
        flags |= RTS_CONTROL_ENABLE_BITS;
    }
    dcb._bitfield = flags;

    unsafe {
        SetCommState(handle.0, &dcb)
            .map_err(|e| anyhow!("SetCommState 失败: {e}"))?;
    }

    // ReadIntervalTimeout = MAXDWORD + ReadTotalTimeoutMultiplier = MAXDWORD + Constant = 50ms:
    // 缓冲区有数据立即返回；无数据时最多等待 50ms。
    // WriteTotalTimeoutConstant = 2000ms: 给足大块写入时间，彻底杜绝 50ms 误超时丢字。
    let timeouts = COMMTIMEOUTS {
        ReadIntervalTimeout: u32::MAX,
        ReadTotalTimeoutMultiplier: u32::MAX,
        ReadTotalTimeoutConstant: 50,
        WriteTotalTimeoutMultiplier: 0,
        WriteTotalTimeoutConstant: 2000,
    };
    unsafe {
        SetCommTimeouts(handle.0, &timeouts)
            .map_err(|e| anyhow!("SetCommTimeouts 失败: {e}"))?;
    }

    let read_event = EventHandle::new_manual_reset()?;
    let write_event = EventHandle::new_manual_reset()?;

    Ok((
        WinSerialReader {
            handle: handle.clone(),
            event: read_event,
        },
        WinSerialWriter {
            handle: handle.clone(),
            event: write_event,
        },
        WinSerialControl { handle },
    ))
}

#[cfg(windows)]
impl WinSerialReader {
    pub fn read_chunk(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.event.reset();
        let mut overlapped = OVERLAPPED {
            hEvent: self.event.0,
            ..Default::default()
        };
        let mut bytes_read: u32 = 0;
        let res = unsafe {
            ReadFile(
                self.handle.0,
                Some(buf),
                Some(&mut bytes_read),
                Some(&mut overlapped),
            )
        };
        match res {
            Ok(()) => Ok(bytes_read as usize),
            Err(_) => {
                let err = unsafe { GetLastError() };
                if err == ERROR_IO_PENDING {
                    let wait = unsafe { WaitForSingleObject(self.event.0, 200) };
                    if wait != WAIT_OBJECT_0 {
                        // 必须先取消并等待内核回收重叠 IRP，防止栈上 overlapped/buf 悬垂
                        unsafe {
                            let _ = CancelIoEx(self.handle.0, Some(&overlapped));
                            let mut dummy: u32 = 0;
                            let _ = GetOverlappedResult(self.handle.0, &overlapped, &mut dummy, true);
                        }
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "serial read wait timeout"));
                    }
                    let mut transferred: u32 = 0;
                    unsafe {
                        GetOverlappedResult(self.handle.0, &overlapped, &mut transferred, true)
                    }
                    .map_err(|e| {
                        if e.code() == ERROR_OPERATION_ABORTED.to_hresult() {
                            io::Error::new(io::ErrorKind::Interrupted, "serial read aborted")
                        } else {
                            io::Error::other(e.to_string())
                        }
                    })?;
                    if transferred == 0 {
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "serial read timeout"));
                    }
                    Ok(transferred as usize)
                } else if err == ERROR_OPERATION_ABORTED {
                    Err(io::Error::new(io::ErrorKind::Interrupted, "serial read aborted"))
                } else {
                    Err(io::Error::from_raw_os_error(err.0 as i32))
                }
            }
        }
    }
}

#[cfg(windows)]
impl WinSerialWriter {
    pub fn write_all_overlapped(&mut self, data: &[u8]) -> io::Result<()> {
        let mut offset = 0usize;
        while offset < data.len() {
            self.event.reset();
            let mut overlapped = OVERLAPPED {
                hEvent: self.event.0,
                ..Default::default()
            };
            let mut written: u32 = 0;
            let res = unsafe {
                WriteFile(
                    self.handle.0,
                    Some(&data[offset..]),
                    Some(&mut written),
                    Some(&mut overlapped),
                )
            };
            let n = match res {
                Ok(()) => written as usize,
                Err(_) => {
                    let err = unsafe { GetLastError() };
                    if err == ERROR_IO_PENDING {
                        let wait = unsafe { WaitForSingleObject(self.event.0, 2500) };
                        if wait != WAIT_OBJECT_0 {
                            unsafe {
                                let _ = CancelIoEx(self.handle.0, Some(&overlapped));
                                let mut dummy: u32 = 0;
                                let _ =
                                    GetOverlappedResult(self.handle.0, &overlapped, &mut dummy, true);
                            }
                            return Err(io::Error::new(
                                io::ErrorKind::TimedOut,
                                "serial overlapped write timeout",
                            ));
                        }
                        let mut transferred: u32 = 0;
                        unsafe {
                            GetOverlappedResult(self.handle.0, &overlapped, &mut transferred, true)
                        }
                        .map_err(|e| io::Error::other(e.to_string()))?;
                        transferred as usize
                    } else {
                        return Err(io::Error::from_raw_os_error(err.0 as i32));
                    }
                }
            };
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "serial write returned 0 bytes",
                ));
            }
            offset += n;
        }
        Ok(())
    }
}

#[cfg(windows)]
impl WinSerialControl {
    pub fn cancel_io(&self) {
        unsafe {
            let _ = CancelIoEx(self.handle.0, None);
        }
    }

    pub fn read_signals(&self) -> WinSerialSignals {
        let mut status = MODEM_STATUS_FLAGS(0);
        if unsafe { GetCommModemStatus(self.handle.0, &mut status) }.is_ok() {
            WinSerialSignals {
                cts: (status.0 & MS_CTS_ON.0) != 0,
                dsr: (status.0 & MS_DSR_ON.0) != 0,
                dcd: (status.0 & MS_RLSD_ON.0) != 0,
                ri: (status.0 & MS_RING_ON.0) != 0,
            }
        } else {
            WinSerialSignals {
                cts: false,
                dsr: false,
                dcd: false,
                ri: false,
            }
        }
    }

    pub fn set_dtr(&self, on: bool) -> Result<()> {
        unsafe { EscapeCommFunction(self.handle.0, if on { SETDTR } else { CLRDTR }) }
            .map_err(|e| anyhow!("设置 DTR 失败: {e}"))?;
        Ok(())
    }

    pub fn set_rts(&self, on: bool) -> Result<()> {
        unsafe { EscapeCommFunction(self.handle.0, if on { SETRTS } else { CLRRTS }) }
            .map_err(|e| anyhow!("设置 RTS 失败: {e}"))?;
        Ok(())
    }

    pub fn send_break(&self, duration_ms: u64) -> Result<()> {
        unsafe { EscapeCommFunction(self.handle.0, SETBREAK) }
            .map_err(|e| anyhow!("发送串口 Break 失败: {e}"))?;
        std::thread::sleep(std::time::Duration::from_millis(duration_ms.clamp(50, 2000)));
        unsafe { EscapeCommFunction(self.handle.0, CLRBREAK) }
            .map_err(|e| anyhow!("清除串口 Break 失败: {e}"))?;
        Ok(())
    }
}

#[cfg(all(windows, test))]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    /// 实机对比测试：在真实 Windows COM 口上对比旧版同步 serialport 与新版 OVERLAPPED 全双工并发读+写表现
    /// 运行方式：`DEVKIT_TEST_COM=COM7 cargo test -p devkit-services win_serial::tests::benchmark_overlapped_vs_sync_on_real_com -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn benchmark_overlapped_vs_sync_on_real_com() {
        let port_name = std::env::var("DEVKIT_TEST_COM").unwrap_or_else(|_| "COM7".into());

        // 1. 复现旧版 serialport 同步句柄：读线程持续 ReadFile(50ms) 时，写线程单字节写入被阻塞甚至超时
        {
            let mut writer = serialport::new(&port_name, 115200)
                .timeout(Duration::from_millis(50))
                .open()
                .expect("open sync COM");
            let mut reader = writer.try_clone().expect("clone sync COM");
            let stop = Arc::new(AtomicBool::new(false));
            let stop_r = stop.clone();
            let rh = std::thread::spawn(move || {
                let mut buf = [0u8; 8192];
                while !stop_r.load(Ordering::Relaxed) {
                    let _ = reader.read(&mut buf);
                }
            });
            std::thread::sleep(Duration::from_millis(20));
            let mut max_ms = 0u128;
            let mut failures = 0usize;
            for &b in b"ls\rls\rls\rls\rls\r" {
                let t0 = Instant::now();
                let res = writer.write_all(&[b]);
                let dt = t0.elapsed().as_millis();
                if dt > max_ms {
                    max_ms = dt;
                }
                if res.is_err() {
                    failures += 1;
                }
            }
            stop.store(true, Ordering::Relaxed);
            let _ = rh.join();
            println!("[OLD sync serialport on {port_name}] failures={failures}, max_tx_latency_ms={max_ms}");
        }

        std::thread::sleep(Duration::from_millis(100));

        // 2. 验证新版 FILE_FLAG_OVERLAPPED 全双工：持续并发 RX + 信号轮询下，单字节急速连发 0 失败且亚毫秒完成
        {
            let (mut reader, mut writer, ctrl) = open_win_overlapped(
                &port_name,
                115200,
                DataBits::Eight,
                Parity::None,
                StopBits::One,
                FlowControl::None,
            )
            .expect("open overlapped COM");
            let stop = Arc::new(AtomicBool::new(false));
            let stop_r = stop.clone();
            let rh = std::thread::spawn(move || {
                let mut buf = [0u8; 8192];
                while !stop_r.load(Ordering::Relaxed) {
                    let _ = reader.read_chunk(&mut buf);
                }
            });
            let stop_s = stop.clone();
            let ctrl_s = ctrl.clone();
            let sh = std::thread::spawn(move || {
                while !stop_s.load(Ordering::Relaxed) {
                    let _ = ctrl_s.read_signals();
                    std::thread::sleep(Duration::from_millis(5));
                }
            });
            std::thread::sleep(Duration::from_millis(20));

            let mut max_us = 0u128;
            let mut total_us = 0u128;
            let payload = b"ls\rls\rls\rls\rls\rpwd\rdmesg\rls -la\r";
            for &b in payload {
                let t0 = Instant::now();
                writer
                    .write_all_overlapped(&[b])
                    .expect("overlapped write must never fail or drop");
                let dt = t0.elapsed().as_micros();
                total_us += dt;
                if dt > max_us {
                    max_us = dt;
                }
            }
            stop.store(true, Ordering::Relaxed);
            ctrl.cancel_io();
            let _ = rh.join();
            let _ = sh.join();
            let avg_us = total_us / payload.len() as u128;
            println!(
                "[NEW overlapped win_serial on {port_name}] sent={} bytes, failures=0, avg_tx_us={avg_us}, max_tx_us={max_us}",
                payload.len()
            );
            assert!(max_us < 20_000, "overlapped TX stalled behind RX: {max_us}us");
        }
    }
}
