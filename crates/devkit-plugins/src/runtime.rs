use anyhow::{anyhow, Result};
use rquickjs::{Context, Function, Runtime};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc as tokio_mpsc, oneshot};
use url::Url;

const DEFAULT_MEMORY_LIMIT: usize = 32 * 1024 * 1024;
const DEFAULT_STACK_LIMIT: usize = 1024 * 1024;

#[derive(Debug, Clone)]
pub struct RuntimeLog {
    pub level: String,
    pub message: String,
}

pub trait PluginRuntime: Send {
    fn load_source(&mut self, source: &str) -> Result<()>;
    fn invoke_action(&mut self, action_id: &str, args: Value, timeout: Duration) -> Result<Value>;
    fn drain_logs(&mut self) -> Vec<RuntimeLog>;
    fn abort_handle(&self) -> Arc<AtomicBool>;
}

pub struct RQuickJsRuntime {
    runtime: Runtime,
    context: Context,
    aborted: Arc<AtomicBool>,
    deadline: Arc<Mutex<Option<Instant>>>,
    logs: Arc<Mutex<Vec<RuntimeLog>>>,
}

impl RQuickJsRuntime {
    pub fn new() -> Result<Self> {
        let runtime = Runtime::new().map_err(|e| anyhow!("初始化 QuickJS 失败: {e}"))?;
        runtime.set_memory_limit(DEFAULT_MEMORY_LIMIT);
        runtime.set_max_stack_size(DEFAULT_STACK_LIMIT);

        let aborted = Arc::new(AtomicBool::new(false));
        let deadline: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
        let aborted_cb = aborted.clone();
        let deadline_cb = deadline.clone();

        runtime.set_interrupt_handler(Some(Box::new(move || {
            if aborted_cb.load(Ordering::Relaxed) {
                return true;
            }
            if let Ok(guard) = deadline_cb.lock() {
                if let Some(limit) = *guard {
                    if Instant::now() >= limit {
                        return true;
                    }
                }
            }
            false
        })));

        let context = Context::full(&runtime).map_err(|e| anyhow!("创建 QuickJS Context 失败: {e}"))?;
        let logs: Arc<Mutex<Vec<RuntimeLog>>> = Arc::new(Mutex::new(Vec::new()));

        let logs_cb = logs.clone();
        context.with(|ctx| -> Result<()> {
            let globals = ctx.globals();
            let host_log = Function::new(ctx.clone(), move |level: String, message: String| {
                if let Ok(mut guard) = logs_cb.lock() {
                    if guard.len() < 300 {
                        guard.push(RuntimeLog { level, message });
                    }
                }
            })
            .map_err(|e| anyhow!("注册宿主日志函数失败: {e}"))?;
            globals
                .set("__devkit_log", host_log)
                .map_err(|e| anyhow!("挂载 __devkit_log 失败: {e}"))?;

            // 注入轻量标准 Web 辅助与插件宿主基础对象，无需外部 Node 运行时
            let bootstrap = r#"
                globalThis.console = {
                    log: (...a) => __devkit_log("info", a.map(String).join(" ")),
                    warn: (...a) => __devkit_log("warn", a.map(String).join(" ")),
                    error: (...a) => __devkit_log("error", a.map(String).join(" "))
                };
                globalThis.__devkit_actions = {};
                globalThis.devkit = {
                    registerAction(id, fn) {
                        globalThis.__devkit_actions[String(id)] = fn;
                    },
                    log(level, msg) {
                        __devkit_log(String(level || "info"), String(msg ?? ""));
                    }
                };
            "#;
            ctx.eval::<(), _>(bootstrap)
                .map_err(|e| anyhow!("初始化插件沙箱引导脚本失败: {e}"))?;
            Ok(())
        })?;

        Ok(Self {
            runtime,
            context,
            aborted,
            deadline,
            logs,
        })
    }

    fn set_deadline(&self, timeout: Option<Duration>) {
        if let Ok(mut g) = self.deadline.lock() {
            *g = timeout.map(|d| Instant::now() + d);
        }
    }
}

impl PluginRuntime for RQuickJsRuntime {
    fn load_source(&mut self, source: &str) -> Result<()> {
        self.aborted.store(false, Ordering::Relaxed);
        self.set_deadline(Some(Duration::from_secs(5)));
        let res = self.context.with(|ctx| {
            ctx.eval::<(), _>(source)
                .map_err(|e| anyhow!("加载插件脚本失败: {e}"))
        });
        self.set_deadline(None);
        res
    }

    fn invoke_action(&mut self, action_id: &str, args: Value, timeout: Duration) -> Result<Value> {
        self.aborted.store(false, Ordering::Relaxed);
        self.set_deadline(Some(timeout));
        let args_json = serde_json::to_string(&args)?;
        let action_json = serde_json::to_string(action_id)?;
        let script = format!(
            r#"(() => {{
                const fn = globalThis.__devkit_actions[{action_json}];
                if (typeof fn !== "function") throw new Error("未注册的插件动作: " + {action_json});
                const res = fn(JSON.parse({args_str}));
                return JSON.stringify(res === undefined ? null : res);
            }})()"#,
            action_json = action_json,
            args_str = serde_json::to_string(&args_json)?
        );

        let result = self.context.with(|ctx| {
            let raw: String = ctx
                .eval(script)
                .map_err(|e| anyhow!("插件动作执行失败或超时: {e}"))?;
            serde_json::from_str::<Value>(&raw).map_err(|e| anyhow!("解析插件返回值失败: {e}"))
        });

        self.set_deadline(None);
        self.runtime.run_gc();
        result
    }

    fn drain_logs(&mut self) -> Vec<RuntimeLog> {
        if let Ok(mut g) = self.logs.lock() {
            std::mem::take(&mut *g)
        } else {
            Vec::new()
        }
    }

    fn abort_handle(&self) -> Arc<AtomicBool> {
        self.aborted.clone()
    }
}

// ============================================================================
// API v2 异步 QuickJS 插件宿主（原生兼容 DevKit-Plugins CommonJS 官方插件）
// ============================================================================

#[derive(Debug, Clone)]
pub struct HostRpcRequest {
    pub rpc_id: u64,
    pub method: String,
    pub args: Value,
}

#[derive(Debug, Clone)]
pub enum HostPluginOutput {
    Log { level: String, message: String },
    State(Value),
    Fatal(String),
}

#[derive(Debug, Clone)]
pub struct AsyncPluginLaunch {
    pub source: String,
    pub config: Value,
    pub session: Value,
    pub auto_enabled: bool,
    pub has_auth_capability: bool,
}

#[derive(Debug, Clone)]
pub struct ActivateSummary {
    pub has_run: bool,
    pub has_on_data: bool,
}

enum HostCmd {
    Activate {
        launch: AsyncPluginLaunch,
        reply: oneshot::Sender<Result<ActivateSummary>>,
    },
    Run {
        action_id: String,
        args: Value,
        cpu_timeout: Duration,
        reply: oneshot::Sender<Result<Value>>,
    },
    OnData {
        text: String,
        bytes: Vec<u8>,
        received_at: u64,
        dispatch_on_data: bool,
    },
    RpcReply {
        rpc_id: u64,
        result: std::result::Result<Value, String>,
    },
    Dispose {
        reply: oneshot::Sender<()>,
    },
}

const ASYNC_BOOTSTRAP_JS: &str = r#"
'use strict';

if (typeof Object.hasOwn !== 'function') {
  Object.hasOwn = (obj, prop) => Object.prototype.hasOwnProperty.call(obj, prop);
}

// ---------- UTF-8 / HEX / Base64 编解码与 Node 兼容 Buffer ----------
const __B64_CHARS = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/';
const __B64_REV = new Int16Array(128).fill(-1);
for (let i = 0; i < __B64_CHARS.length; i++) __B64_REV[__B64_CHARS.charCodeAt(i)] = i;

function __utf8Encode(str) {
  const s = String(str);
  const out = [];
  for (let i = 0; i < s.length; i++) {
    let cp = s.charCodeAt(i);
    if (cp >= 0xd800 && cp <= 0xdbff && i + 1 < s.length) {
      const lo = s.charCodeAt(i + 1);
      if (lo >= 0xdc00 && lo <= 0xdfff) {
        cp = 0x10000 + ((cp - 0xd800) << 10) + (lo - 0xdc00);
        i++;
      }
    }
    if (cp < 0x80) out.push(cp);
    else if (cp < 0x800) out.push(0xc0 | (cp >> 6), 0x80 | (cp & 0x3f));
    else if (cp < 0x10000) out.push(0xe0 | (cp >> 12), 0x80 | ((cp >> 6) & 0x3f), 0x80 | (cp & 0x3f));
    else out.push(0xf0 | (cp >> 18), 0x80 | ((cp >> 12) & 0x3f), 0x80 | ((cp >> 6) & 0x3f), 0x80 | (cp & 0x3f));
  }
  return new Uint8Array(out);
}

function __utf8Decode(bytes) {
  let out = '';
  for (let i = 0; i < bytes.length; ) {
    const b0 = bytes[i++];
    if (b0 < 0x80) { out += String.fromCharCode(b0); continue; }
    if ((b0 & 0xe0) === 0xc0 && i < bytes.length) {
      const cp = ((b0 & 0x1f) << 6) | (bytes[i++] & 0x3f);
      out += String.fromCharCode(cp);
    } else if ((b0 & 0xf0) === 0xe0 && i + 1 < bytes.length) {
      const cp = ((b0 & 0x0f) << 12) | ((bytes[i++] & 0x3f) << 6) | (bytes[i++] & 0x3f);
      out += String.fromCharCode(cp);
    } else if ((b0 & 0xf8) === 0xf0 && i + 2 < bytes.length) {
      const cp = ((b0 & 0x07) << 18) | ((bytes[i++] & 0x3f) << 12) | ((bytes[i++] & 0x3f) << 6) | (bytes[i++] & 0x3f);
      const u = cp - 0x10000;
      out += String.fromCharCode(0xd800 + (u >> 10), 0xdc00 + (u & 0x3ff));
    } else {
      out += '\ufffd';
    }
  }
  return out;
}

function __hexDecode(str) {
  const s = String(str);
  const len = Math.floor(s.length / 2);
  const out = new Uint8Array(len);
  for (let i = 0; i < len; i++) {
    const hi = parseInt(s[i * 2], 16);
    const lo = parseInt(s[i * 2 + 1], 16);
    if (Number.isNaN(hi) || Number.isNaN(lo)) break;
    out[i] = (hi << 4) | lo;
  }
  return out;
}

function __base64Decode(str) {
  const clean = String(str).replace(/[^A-Za-z0-9+/]/g, '');
  const out = [];
  for (let i = 0; i < clean.length; i += 4) {
    const a = __B64_REV[clean.charCodeAt(i)] ?? 0;
    const b = i + 1 < clean.length ? (__B64_REV[clean.charCodeAt(i + 1)] ?? 0) : -1;
    const c = i + 2 < clean.length ? (__B64_REV[clean.charCodeAt(i + 2)] ?? -1) : -1;
    const d = i + 3 < clean.length ? (__B64_REV[clean.charCodeAt(i + 3)] ?? -1) : -1;
    if (b >= 0) out.push(((a << 2) | (b >> 4)) & 0xff);
    if (c >= 0) out.push((((b & 15) << 4) | (c >> 2)) & 0xff);
    if (d >= 0) out.push((((c & 3) << 6) | d) & 0xff);
  }
  return new Uint8Array(out);
}

class Buffer extends Uint8Array {
  static isBuffer(v) { return v instanceof Buffer; }
  static alloc(size, fill) {
    const buf = new Buffer(size | 0);
    if (fill !== undefined) buf.fill(typeof fill === 'number' ? fill : 0);
    return buf;
  }
  static from(value, encoding) {
    if (typeof value === 'string') {
      const enc = String(encoding || 'utf8').toLowerCase();
      let arr;
      if (enc === 'hex') arr = __hexDecode(value);
      else if (enc === 'base64' || enc === 'base64url') arr = __base64Decode(value.replace(/-/g, '+').replace(/_/g, '/'));
      else arr = __utf8Encode(value);
      const buf = new Buffer(arr.length);
      buf.set(arr);
      return buf;
    }
    if (value instanceof Uint8Array || Array.isArray(value)) {
      const buf = new Buffer(value.length);
      buf.set(value);
      return buf;
    }
    if (value && typeof value.byteLength === 'number') {
      return new Buffer(new Uint8Array(value));
    }
    return new Buffer(0);
  }
  static concat(list, totalLength) {
    let len = totalLength !== undefined ? totalLength : 0;
    if (totalLength === undefined) {
      for (const item of list) len += item.length;
    }
    const out = new Buffer(len);
    let offset = 0;
    for (const item of list) {
      if (offset >= len) break;
      const slice = offset + item.length > len ? item.subarray(0, len - offset) : item;
      out.set(slice, offset);
      offset += slice.length;
    }
    return out;
  }
  static byteLength(value, encoding) {
    if (typeof value === 'string') return Buffer.from(value, encoding).length;
    return value && typeof value.byteLength === 'number' ? value.byteLength : 0;
  }
  subarray(start, end) {
    const view = super.subarray(start, end);
    return new Buffer(view.buffer, view.byteOffset, view.byteLength);
  }
  slice(start, end) {
    return this.subarray(start, end);
  }
  indexOf(needle, byteOffset = 0) {
    let start = Math.max(0, byteOffset | 0);
    if (typeof needle === 'number') {
      const b = needle & 0xff;
      for (let i = start; i < this.length; i++) if (this[i] === b) return i;
      return -1;
    }
    const sub = typeof needle === 'string' ? Buffer.from(needle, 'utf8') : needle;
    if (!sub || sub.length === 0) return start <= this.length ? start : -1;
    if (sub.length > this.length) return -1;
    const limit = this.length - sub.length;
    outer: for (let i = start; i <= limit; i++) {
      for (let j = 0; j < sub.length; j++) {
        if (this[i + j] !== sub[j]) continue outer;
      }
      return i;
    }
    return -1;
  }
  toString(encoding = 'utf8') {
    const enc = String(encoding).toLowerCase();
    if (enc === 'hex') {
      let s = '';
      for (let i = 0; i < this.length; i++) s += this[i].toString(16).padStart(2, '0');
      return s;
    }
    if (enc === 'base64') {
      let s = '';
      for (let i = 0; i < this.length; i += 3) {
        const a = this[i];
        const b = i + 1 < this.length ? this[i + 1] : 0;
        const c = i + 2 < this.length ? this[i + 2] : 0;
        s += __B64_CHARS[a >> 2];
        s += __B64_CHARS[((a & 3) << 4) | (b >> 4)];
        s += i + 1 < this.length ? __B64_CHARS[((b & 15) << 2) | (c >> 6)] : '=';
        s += i + 2 < this.length ? __B64_CHARS[c & 63] : '=';
      }
      return s;
    }
    return __utf8Decode(this);
  }
}
globalThis.Buffer = Buffer;

// ---------- Rust url::Url 驱动的标准 URL ----------
class URL {
  constructor(input, base) {
    const raw = __devkit_parse_url(String(input), base === undefined ? '' : String(base));
    const parsed = JSON.parse(raw);
    if (parsed.error) throw new TypeError(parsed.error);
    this.href = parsed.href;
    this.protocol = parsed.protocol;
    this.origin = parsed.origin;
    this.host = parsed.host;
    this.hostname = parsed.hostname;
    this.port = parsed.port;
    this.pathname = parsed.pathname;
    this.search = parsed.search;
    this.hash = parsed.hash;
    this.username = parsed.username;
    this.password = parsed.password;
  }
  toString() { return this.href; }
  toJSON() { return this.href; }
}
globalThis.URL = URL;

// ---------- AbortSignal / AbortController ----------
class AbortSignal {
  constructor() {
    this.aborted = false;
    this.reason = undefined;
    this._listeners = [];
  }
  throwIfAborted() {
    if (this.aborted) throw this.reason ?? new Error('插件已停止');
  }
  addEventListener(type, fn, opts) {
    if (type !== 'abort' || typeof fn !== 'function') return;
    if (this.aborted) { try { fn(); } catch {} return; }
    this._listeners.push({ fn, once: Boolean(opts && opts.once) });
  }
  removeEventListener(type, fn) {
    if (type !== 'abort') return;
    this._listeners = this._listeners.filter((l) => l.fn !== fn);
  }
  _trigger(reason) {
    if (this.aborted) return;
    this.aborted = true;
    this.reason = reason ?? new Error('插件已停止');
    const copy = this._listeners.slice();
    this._listeners = [];
    for (const item of copy) {
      try { item.fn(); } catch {}
    }
  }
}
class AbortController {
  constructor() { this.signal = new AbortSignal(); }
  abort(reason) { this.signal._trigger(reason); }
}
globalThis.AbortSignal = AbortSignal;
globalThis.AbortController = AbortController;

// ---------- 定时器 ----------
const __timers = new Map();
globalThis.setTimeout = function setTimeout(fn, delay, ...args) {
  if (typeof fn !== 'function') throw new TypeError('setTimeout 需要回调函数');
  const ms = Math.max(0, Number(delay) || 0);
  const id = __devkit_set_timeout(ms);
  __timers.set(id, () => fn(...args));
  return id;
};
globalThis.clearTimeout = function clearTimeout(id) {
  if (id === undefined || id === null) return;
  if (__timers.delete(Number(id))) {
    __devkit_clear_timeout(Number(id));
  }
};
globalThis.__devkit_fire_timer = function (id) {
  const fn = __timers.get(id);
  if (!fn) return;
  __timers.delete(id);
  fn();
};

// ---------- console & 兼容旧 devkit.registerAction ----------
globalThis.console = {
  log: (...a) => __devkit_log('info', a.map(String).join(' ')),
  warn: (...a) => __devkit_log('warn', a.map(String).join(' ')),
  error: (...a) => __devkit_log('error', a.map(String).join(' '))
};
globalThis.__devkit_actions = {};
globalThis.devkit = {
  registerAction(id, fn) { globalThis.__devkit_actions[String(id)] = fn; },
  log(level, msg) { __devkit_log(String(level || 'info'), String(msg ?? '')); }
};

// ---------- 宿主 RPC Promise 桥 ----------
let __rpcSeq = 0;
const __rpcPending = new Map();
const __controller = new AbortController();
const __streamSubs = new Map();
let __subSeq = 0;
let __pluginInstance = null;

function __rpc(method, args) {
  if (__controller.signal.aborted) return Promise.reject(new Error('插件已停止'));
  const id = ++__rpcSeq;
  return new Promise((resolve, reject) => {
    __rpcPending.set(id, { resolve, reject });
    __devkit_rpc_send(id, String(method), JSON.stringify(args === undefined ? [] : args));
  });
}

globalThis.__devkit_rpc_reply = function (id, ok, payloadJson) {
  const entry = __rpcPending.get(id);
  if (!entry) return;
  __rpcPending.delete(id);
  if (ok) {
    try { entry.resolve(JSON.parse(payloadJson)); }
    catch { entry.resolve(null); }
  } else {
    entry.reject(new Error(String(payloadJson || '宿主请求失败')));
  }
};

function __normalizeWriteData(data) {
  if (data instanceof Uint8Array) return Array.from(data);
  return data;
}

globalThis.__devkit_activate = function (callId, source, configJson, sessionJson, autoEnabled, hasAuth) {
  const run = async () => {
    const module = { exports: {} };
    const exports = module.exports;
    const require = (spec) => { throw new Error('沙箱插件不支持外部模块 require: ' + spec); };
    const loader = new Function('exports', 'require', 'module', source);
    loader(exports, require, module);

    const exported = module.exports || exports;
    const activateFn = typeof exported.activate === 'function'
      ? exported.activate
      : (exported.default && typeof exported.default.activate === 'function' ? exported.default.activate : null);

    if (!activateFn) {
      if (Object.keys(globalThis.__devkit_actions).length > 0) {
        __pluginInstance = {
          async run(actionId, args) {
            const fn = globalThis.__devkit_actions[String(actionId)];
            if (typeof fn !== 'function') throw new Error('未注册的插件动作: ' + actionId);
            return await fn(args);
          },
          async dispose() {}
        };
        return { hasRun: true, hasOnData: false };
      }
      throw new Error('插件入口须导出 activate(ctx)');
    }

    const ctx = {
      config: JSON.parse(configJson),
      session: JSON.parse(sessionJson),
      autoEnabled: Boolean(autoEnabled),
      signal: __controller.signal,
      stream: {
        write: (data, options) => __rpc('stream.write', [__normalizeWriteData(data), options ?? {}]),
        exchange: (data, options) => __rpc('stream.exchange', [__normalizeWriteData(data), options ?? {}]),
        subscribe: (listener) => {
          if (typeof listener !== 'function') throw new Error('stream.subscribe 需要函数');
          const id = 'sub-' + (++__subSeq);
          __streamSubs.set(id, listener);
          return () => { __streamSubs.delete(id); };
        },
        acquire: async () => {
          const reply = await __rpc('stream.acquire', []);
          let released = false;
          return {
            connectionId: reply.connectionId,
            write: (data, options) => released
              ? Promise.reject(new Error('流事务已结束'))
              : __rpc('stream.lease.write', [reply.leaseId, __normalizeWriteData(data), options ?? {}]),
            release: async () => {
              if (released) return;
              released = true;
              await __rpc('stream.lease.release', [reply.leaseId]);
            }
          };
        },
        hold: (options) => __rpc('stream.hold', [options ?? {}]),
        releaseHold: (replay) => __rpc('stream.releaseHold', [replay === true])
      },
      auth: hasAuth ? {
        login: (options) => __rpc('auth.login', [options ?? {}]),
        request: (options) => __rpc('auth.request', [options ?? {}])
      } : undefined,
      log: (level, text) => __devkit_log(String(level || 'info'), String(text ?? '').slice(0, 4096)),
      state: (value) => __devkit_state(JSON.stringify(value === undefined ? null : value))
    };

    const inst = await activateFn(ctx);
    if (!inst || typeof inst !== 'object') throw new Error('activate 须返回插件实例对象');
    __pluginInstance = inst;
    return {
      hasRun: typeof inst.run === 'function',
      hasOnData: typeof inst.onData === 'function'
    };
  };

  run().then(
    (res) => __devkit_settle_call(callId, true, JSON.stringify(res === undefined ? null : res)),
    (err) => __devkit_settle_call(callId, false, err instanceof Error ? err.message : String(err))
  );
};

globalThis.__devkit_run_action = function (callId, actionId, argsJson) {
  const run = async () => {
    if (!__pluginInstance || typeof __pluginInstance.run !== 'function') {
      throw new Error('插件没有实现 run');
    }
    const args = JSON.parse(argsJson);
    return await __pluginInstance.run(String(actionId), args);
  };
  run().then(
    (res) => __devkit_settle_call(callId, true, JSON.stringify(res === undefined ? null : res)),
    (err) => __devkit_settle_call(callId, false, err instanceof Error ? err.message : String(err))
  );
};

globalThis.__devkit_dispatch_data = function (text, bytesArrJson, receivedAt, dispatchOnData) {
  if (__controller.signal.aborted) return;
  const bytes = JSON.parse(bytesArrJson);
  const event = { type: 'data', text: String(text || ''), bytes, receivedAt: Number(receivedAt) || Date.now() };
  for (const listener of __streamSubs.values()) {
    try { listener(event); }
    catch (err) { __devkit_log('error', 'data 监听回调异常：' + (err instanceof Error ? err.message : String(err))); }
  }
  if (dispatchOnData && __pluginInstance && typeof __pluginInstance.onData === 'function') {
    Promise.resolve(__pluginInstance.onData(event)).catch((err) => {
      __devkit_log('error', 'onData 异常：' + (err instanceof Error ? err.message : String(err)));
    });
  }
};

globalThis.__devkit_dispose = function (callId) {
  const run = async () => {
    __controller.abort(new Error('插件已停止'));
    __streamSubs.clear();
    for (const entry of __rpcPending.values()) {
      entry.reject(new Error('插件已停止'));
    }
    __rpcPending.clear();
    if (__pluginInstance && typeof __pluginInstance.dispose === 'function') {
      await __pluginInstance.dispose();
    }
    __pluginInstance = null;
    return true;
  };
  run().then(
    () => __devkit_settle_call(callId, true, 'true'),
    () => __devkit_settle_call(callId, true, 'true')
  );
};
"#;

pub struct AsyncPluginHost {
    cmd_tx: std_mpsc::Sender<HostCmd>,
    aborted: Arc<AtomicBool>,
}

impl AsyncPluginHost {
    pub fn spawn(
        rpc_tx: tokio_mpsc::UnboundedSender<HostRpcRequest>,
        out_tx: tokio_mpsc::UnboundedSender<HostPluginOutput>,
    ) -> Result<Self> {
        let (cmd_tx, cmd_rx) = std_mpsc::channel::<HostCmd>();
        let aborted = Arc::new(AtomicBool::new(false));
        let aborted_thread = aborted.clone();

        let (init_tx, init_rx) = std_mpsc::sync_channel::<Result<()>>(1);

        std::thread::Builder::new()
            .name("devkit-plugin-js".into())
            .spawn(move || {
                struct JsLoopState {
                    _runtime: Runtime,
                    context: Context,
                    deadline: Arc<Mutex<Option<Instant>>>,
                    timers: Arc<Mutex<BTreeMap<(Instant, u64), u64>>>,
                    pending_calls: Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>>,
                }

                let init_result = (|| -> Result<JsLoopState> {
                    let runtime =
                        Runtime::new().map_err(|e| anyhow!("初始化 QuickJS 失败: {e}"))?;
                    runtime.set_memory_limit(DEFAULT_MEMORY_LIMIT);
                    runtime.set_max_stack_size(DEFAULT_STACK_LIMIT);

                    let deadline: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
                    let aborted_cb = aborted_thread.clone();
                    let deadline_cb = deadline.clone();
                    runtime.set_interrupt_handler(Some(Box::new(move || {
                        if aborted_cb.load(Ordering::Relaxed) {
                            return true;
                        }
                        if let Ok(g) = deadline_cb.lock() {
                            if let Some(limit) = *g {
                                if Instant::now() >= limit {
                                    return true;
                                }
                            }
                        }
                        false
                    })));

                    let context = Context::full(&runtime)
                        .map_err(|e| anyhow!("创建 QuickJS Context 失败: {e}"))?;

                    let timers: Arc<Mutex<BTreeMap<(Instant, u64), u64>>> =
                        Arc::new(Mutex::new(BTreeMap::new()));
                    let timer_seq = Arc::new(std::sync::atomic::AtomicU64::new(1));
                    let pending_calls: Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>> =
                        Arc::new(Mutex::new(HashMap::new()));

                    let out_log = out_tx.clone();
                    let out_state = out_tx.clone();
                    let rpc_sender = rpc_tx.clone();
                    let timers_set = timers.clone();
                    let timer_seq_set = timer_seq.clone();
                    let timers_clr = timers.clone();
                    let calls_settle = pending_calls.clone();

                    context.with(|ctx| -> Result<()> {
                        let globals = ctx.globals();

                        globals.set(
                            "__devkit_log",
                            Function::new(ctx.clone(), move |level: String, message: String| {
                                let _ = out_log.send(HostPluginOutput::Log { level, message });
                            })?,
                        )?;

                        globals.set(
                            "__devkit_state",
                            Function::new(ctx.clone(), move |json_str: String| {
                                if let Ok(v) = serde_json::from_str::<Value>(&json_str) {
                                    let _ = out_state.send(HostPluginOutput::State(v));
                                }
                            })?,
                        )?;

                        globals.set(
                            "__devkit_parse_url",
                            Function::new(ctx.clone(), move |raw: String, base: String| -> String {
                                let parsed = if base.is_empty() {
                                    Url::parse(&raw)
                                } else {
                                    Url::parse(&base).and_then(|b| b.join(&raw))
                                };
                                match parsed {
                                    Ok(u) => {
                                        let protocol = format!("{}:", u.scheme());
                                        let origin = u.origin().ascii_serialization();
                                        let hostname = u.host_str().unwrap_or("").to_string();
                                        let port = u.port().map(|p| p.to_string()).unwrap_or_default();
                                        let host = if port.is_empty() {
                                            hostname.clone()
                                        } else {
                                            format!("{hostname}:{port}")
                                        };
                                        let search = u
                                            .query()
                                            .map(|q| format!("?{q}"))
                                            .unwrap_or_default();
                                        let hash = u
                                            .fragment()
                                            .map(|f| format!("#{f}"))
                                            .unwrap_or_default();
                                        json!({
                                            "href": u.as_str(),
                                            "protocol": protocol,
                                            "origin": origin,
                                            "host": host,
                                            "hostname": hostname,
                                            "port": port,
                                            "pathname": u.path(),
                                            "search": search,
                                            "hash": hash,
                                            "username": u.username(),
                                            "password": u.password().unwrap_or(""),
                                        })
                                        .to_string()
                                    }
                                    Err(e) => json!({ "error": e.to_string() }).to_string(),
                                }
                            })?,
                        )?;

                        globals.set(
                            "__devkit_set_timeout",
                            Function::new(ctx.clone(), move |ms: f64| -> u64 {
                                let id = timer_seq_set.fetch_add(1, Ordering::Relaxed);
                                let delay = Duration::from_millis(ms.clamp(0.0, 600_000.0) as u64);
                                let due = Instant::now() + delay;
                                if let Ok(mut map) = timers_set.lock() {
                                    map.insert((due, id), id);
                                }
                                id
                            })?,
                        )?;

                        globals.set(
                            "__devkit_clear_timeout",
                            Function::new(ctx.clone(), move |id: u64| {
                                if let Ok(mut map) = timers_clr.lock() {
                                    map.retain(|_, v| *v != id);
                                }
                            })?,
                        )?;

                        globals.set(
                            "__devkit_rpc_send",
                            Function::new(
                                ctx.clone(),
                                move |rpc_id: u64, method: String, args_json: String| {
                                    let args = serde_json::from_str(&args_json)
                                        .unwrap_or_else(|_| json!([]));
                                    let _ = rpc_sender.send(HostRpcRequest {
                                        rpc_id,
                                        method,
                                        args,
                                    });
                                },
                            )?,
                        )?;

                        globals.set(
                            "__devkit_settle_call",
                            Function::new(
                                ctx.clone(),
                                move |call_id: u64, ok: bool, payload: String| {
                                    if let Ok(mut map) = calls_settle.lock() {
                                        if let Some(tx) = map.remove(&call_id) {
                                            if ok {
                                                let val = serde_json::from_str(&payload)
                                                    .unwrap_or(Value::Null);
                                                let _ = tx.send(Ok(val));
                                            } else {
                                                let _ = tx.send(Err(anyhow!(payload)));
                                            }
                                        }
                                    }
                                },
                            )?,
                        )?;

                        ctx.eval::<(), _>(ASYNC_BOOTSTRAP_JS)
                            .map_err(|e| anyhow!("初始化异步插件沙箱失败: {e}"))?;
                        Ok(())
                    })?;

                    Ok(JsLoopState {
                        _runtime: runtime,
                        context,
                        deadline,
                        timers,
                        pending_calls,
                    })
                })();

                let JsLoopState {
                    _runtime,
                    context,
                    deadline,
                    timers,
                    pending_calls,
                } = match init_result {
                    Ok(v) => {
                        let _ = init_tx.send(Ok(()));
                        v
                    }
                    Err(e) => {
                        let _ = init_tx.send(Err(e));
                        return;
                    }
                };

                let set_dl = |d: Option<Duration>| {
                    if let Ok(mut g) = deadline.lock() {
                        *g = d.map(|dur| Instant::now() + dur);
                    }
                };

                let pump_jobs = |context: &Context, max_cpu: Duration| {
                    set_dl(Some(max_cpu));
                    context.with(|ctx| {
                        let _ = ctx.drain_jobs();
                    });
                    set_dl(None);
                };

                let mut next_call_id: u64 = 1;

                loop {
                    // 计算最近到期的 JS 定时器时间
                    let next_due = timers
                        .lock()
                        .ok()
                        .and_then(|m| m.keys().next().map(|(due, _)| *due));

                    let cmd = match next_due {
                        Some(due) => {
                            let now = Instant::now();
                            if due <= now {
                                None
                            } else {
                                match cmd_rx.recv_timeout(due.saturating_duration_since(now)) {
                                    Ok(c) => Some(c),
                                    Err(std_mpsc::RecvTimeoutError::Timeout) => None,
                                    Err(std_mpsc::RecvTimeoutError::Disconnected) => break,
                                }
                            }
                        }
                        None => match cmd_rx.recv() {
                            Ok(c) => Some(c),
                            Err(_) => break,
                        },
                    };

                    // 先触发所有已到期的 JS 定时器
                    let expired_ids: Vec<u64> = {
                        let now = Instant::now();
                        let mut out = Vec::new();
                        if let Ok(mut map) = timers.lock() {
                            while let Some((&(due, id), _)) = map.iter().next() {
                                if due <= now {
                                    map.remove(&(due, id));
                                    out.push(id);
                                } else {
                                    break;
                                }
                            }
                        }
                        out
                    };

                    for tid in expired_ids {
                        set_dl(Some(Duration::from_secs(5)));
                        let _ = context.with(|ctx| {
                            ctx.eval::<(), _>(format!("globalThis.__devkit_fire_timer({tid});"))
                        });
                        pump_jobs(&context, Duration::from_secs(5));
                    }

                    let Some(cmd) = cmd else {
                        continue;
                    };

                    match cmd {
                        HostCmd::Activate { launch, reply } => {
                            let call_id = next_call_id;
                            next_call_id += 1;
                            let (val_tx, val_rx) = oneshot::channel();
                            if let Ok(mut m) = pending_calls.lock() {
                                m.insert(call_id, val_tx);
                            }
                            let src_js = serde_json::to_string(&launch.source).unwrap_or_default();
                            let cfg_js = serde_json::to_string(
                                &serde_json::to_string(&launch.config).unwrap_or_else(|_| "{}".into()),
                            )
                            .unwrap_or_default();
                            let sess_js = serde_json::to_string(
                                &serde_json::to_string(&launch.session).unwrap_or_else(|_| "{}".into()),
                            )
                            .unwrap_or_default();
                            let script = format!(
                                "globalThis.__devkit_activate({call_id}, {src_js}, {cfg_js}, {sess_js}, {}, {});",
                                launch.auto_enabled, launch.has_auth_capability
                            );
                            set_dl(Some(Duration::from_secs(5)));
                            let eval_res = context.with(|ctx| ctx.eval::<(), _>(script));
                            pump_jobs(&context, Duration::from_secs(5));
                            if let Err(e) = eval_res {
                                if let Ok(mut m) = pending_calls.lock() {
                                    m.remove(&call_id);
                                }
                                let _ = reply.send(Err(anyhow!("激活插件脚本失败: {e}")));
                            } else {
                                std::thread::spawn(move || {
                                    let res = match val_rx.blocking_recv() {
                                        Ok(Ok(v)) => Ok(ActivateSummary {
                                            has_run: v.get("hasRun").and_then(Value::as_bool).unwrap_or(false),
                                            has_on_data: v.get("hasOnData").and_then(Value::as_bool).unwrap_or(false),
                                        }),
                                        Ok(Err(e)) => Err(e),
                                        Err(_) => Err(anyhow!("插件激活中断")),
                                    };
                                    let _ = reply.send(res);
                                });
                            }
                        }
                        HostCmd::Run {
                            action_id,
                            args,
                            cpu_timeout,
                            reply,
                        } => {
                            let call_id = next_call_id;
                            next_call_id += 1;
                            if let Ok(mut m) = pending_calls.lock() {
                                m.insert(call_id, reply);
                            }
                            let aid_js = serde_json::to_string(&action_id).unwrap_or_default();
                            let args_js = serde_json::to_string(
                                &serde_json::to_string(&args).unwrap_or_else(|_| "null".into()),
                            )
                            .unwrap_or_default();
                            let script = format!(
                                "globalThis.__devkit_run_action({call_id}, {aid_js}, {args_js});"
                            );
                            set_dl(Some(cpu_timeout));
                            let eval_res = context.with(|ctx| ctx.eval::<(), _>(script));
                            pump_jobs(&context, cpu_timeout);
                            if let Err(e) = eval_res {
                                if let Ok(mut m) = pending_calls.lock() {
                                    if let Some(tx) = m.remove(&call_id) {
                                        let _ = tx.send(Err(anyhow!("插件动作执行失败或超时: {e}")));
                                    }
                                }
                            }
                        }
                        HostCmd::OnData {
                            text,
                            bytes,
                            received_at,
                            dispatch_on_data,
                        } => {
                            let text_js = serde_json::to_string(&text).unwrap_or_default();
                            let bytes_js = serde_json::to_string(
                                &serde_json::to_string(&bytes).unwrap_or_else(|_| "[]".into()),
                            )
                            .unwrap_or_default();
                            let script = format!(
                                "globalThis.__devkit_dispatch_data({text_js}, {bytes_js}, {received_at}, {dispatch_on_data});"
                            );
                            set_dl(Some(Duration::from_secs(5)));
                            let _ = context.with(|ctx| ctx.eval::<(), _>(script));
                            pump_jobs(&context, Duration::from_secs(5));
                        }
                        HostCmd::RpcReply { rpc_id, result } => {
                            let (ok, payload_str) = match result {
                                Ok(v) => (true, serde_json::to_string(&v).unwrap_or_else(|_| "null".into())),
                                Err(e) => (false, e),
                            };
                            let payload_js = serde_json::to_string(&payload_str).unwrap_or_default();
                            let script = format!(
                                "globalThis.__devkit_rpc_reply({rpc_id}, {ok}, {payload_js});"
                            );
                            set_dl(Some(Duration::from_secs(5)));
                            let _ = context.with(|ctx| ctx.eval::<(), _>(script));
                            pump_jobs(&context, Duration::from_secs(5));
                        }
                        HostCmd::Dispose { reply } => {
                            let call_id = next_call_id;
                            set_dl(Some(Duration::from_secs(2)));
                            let _ = context.with(|ctx| {
                                ctx.eval::<(), _>(format!("globalThis.__devkit_dispose({call_id});"))
                            });
                            pump_jobs(&context, Duration::from_secs(2));
                            if let Ok(mut m) = pending_calls.lock() {
                                for (_, tx) in m.drain() {
                                    let _ = tx.send(Err(anyhow!("插件已停止")));
                                }
                            }
                            let _ = reply.send(());
                            break;
                        }
                    }
                }
            })
            .map_err(|e| anyhow!("启动插件运行线程失败: {e}"))?;

        init_rx
            .recv()
            .map_err(|_| anyhow!("插件运行线程初始化中断"))??;

        Ok(Self { cmd_tx, aborted })
    }

    pub async fn activate(
        &self,
        launch: AsyncPluginLaunch,
        timeout: Duration,
    ) -> Result<ActivateSummary> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(HostCmd::Activate { launch, reply: tx })
            .map_err(|_| anyhow!("插件运行线程已退出"))?;
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(anyhow!("插件激活通道已关闭")),
            Err(_) => Err(anyhow!("插件激活超时")),
        }
    }

    pub async fn run_action(
        &self,
        action_id: &str,
        args: Value,
        timeout: Duration,
    ) -> Result<Value> {
        let (tx, rx) = oneshot::channel();
        let cpu_timeout = timeout.min(Duration::from_secs(10));
        self.cmd_tx
            .send(HostCmd::Run {
                action_id: action_id.to_string(),
                args,
                cpu_timeout,
                reply: tx,
            })
            .map_err(|_| anyhow!("插件运行线程已退出"))?;
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(anyhow!("插件动作执行中断")),
            Err(_) => {
                self.aborted.store(true, Ordering::Relaxed);
                Err(anyhow!("插件动作执行超时"))
            }
        }
    }

    pub fn push_data(&self, text: String, bytes: Vec<u8>, received_at: u64, dispatch_on_data: bool) {
        let _ = self.cmd_tx.send(HostCmd::OnData {
            text,
            bytes,
            received_at,
            dispatch_on_data,
        });
    }

    pub fn reply_rpc(&self, rpc_id: u64, result: std::result::Result<Value, String>) {
        let _ = self.cmd_tx.send(HostCmd::RpcReply { rpc_id, result });
    }

    pub async fn dispose(&self) {
        let (tx, rx) = oneshot::channel();
        if self.cmd_tx.send(HostCmd::Dispose { reply: tx }).is_ok() {
            let _ = tokio::time::timeout(Duration::from_secs(2), rx).await;
        }
        self.aborted.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn loads_and_invokes_js_plugin_in_isolated_quickjs_sandbox() {
        let mut rt = RQuickJsRuntime::new().unwrap();
        rt.load_source(
            r#"
            devkit.registerAction("echo", (input) => {
                console.log("received", input.msg);
                return { ok: true, echoed: input.msg.toUpperCase() };
            });
            "#,
        )
        .unwrap();

        let res = rt
            .invoke_action("echo", json!({ "msg": "devkit" }), Duration::from_secs(2))
            .unwrap();
        assert_eq!(res["ok"], true);
        assert_eq!(res["echoed"], "DEVKIT");

        let logs = rt.drain_logs();
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].message, "received devkit");
    }

    #[test]
    fn interrupts_infinite_loop_on_timeout_and_recovers() {
        let mut rt = RQuickJsRuntime::new().unwrap();
        rt.load_source(
            r#"
            devkit.registerAction("hang", () => { while (true) {} });
            devkit.registerAction("ping", () => ({ pong: true }));
            "#,
        )
        .unwrap();

        let err = rt.invoke_action("hang", json!({}), Duration::from_millis(80));
        assert!(err.is_err());

        // 同一实例中断后仍能安全恢复执行后续动作
        let ok = rt
            .invoke_action("ping", json!({}), Duration::from_secs(1))
            .unwrap();
        assert_eq!(ok["pong"], true);
    }

    #[tokio::test]
    async fn async_plugin_host_runs_commonjs_activate_with_buffer_url_timer_and_rpc() {
        let (rpc_tx, mut rpc_rx) = tokio_mpsc::unbounded_channel();
        let (out_tx, mut out_rx) = tokio_mpsc::unbounded_channel();
        let host = Arc::new(AsyncPluginHost::spawn(rpc_tx, out_tx).unwrap());

        let written = Arc::new(Mutex::new(Vec::<Value>::new()));
        let written_cb = written.clone();
        let host_rpc = host.clone();
        let rpc_task = tokio::spawn(async move {
            while let Some(req) = rpc_rx.recv().await {
                if req.method == "stream.write" {
                    written_cb.lock().unwrap().push(req.args.clone());
                    host_rpc.reply_rpc(req.rpc_id, Ok(json!({ "ok": true })));
                } else {
                    host_rpc.reply_rpc(req.rpc_id, Ok(Value::Null));
                }
            }
        });

        let src = r#"
            exports.activate = async function activate(ctx) {
                const u = new URL('https://example.com:8443/api/v1?x=1');
                const hexBuf = Buffer.from('DEADBEEF', 'hex');
                ctx.log('info', 'origin=' + u.origin + ' len=' + hexBuf.length + ' idx=' + hexBuf.indexOf(Buffer.from('ADBE', 'hex')));
                return {
                    async run(actionId) {
                        if (actionId === 'ping') {
                            await new Promise((r) => setTimeout(r, 20));
                            await ctx.stream.write('PONG\r\n');
                            ctx.state({ sent: 1 });
                            return { ok: true, origin: u.origin };
                        }
                        throw new Error('unknown');
                    },
                    async onData(ev) {
                        if (ev.text.includes('PING')) {
                            await ctx.stream.write([...Buffer.from('4F4B', 'hex')]);
                        }
                    },
                    async dispose() {}
                };
            };
        "#;

        let summary = host
            .activate(
                AsyncPluginLaunch {
                    source: src.into(),
                    config: json!({}),
                    session: json!({ "transport": "serial", "panelId": "s1", "connectionId": "1" }),
                    auto_enabled: true,
                    has_auth_capability: false,
                },
                Duration::from_secs(5),
            )
            .await
            .unwrap();
        assert!(summary.has_run);
        assert!(summary.has_on_data);

        let res = host
            .run_action("ping", Value::Null, Duration::from_secs(3))
            .await
            .unwrap();
        assert_eq!(res["ok"], true);
        assert_eq!(res["origin"], "https://example.com:8443");

        host.push_data("PING\r\n".into(), b"PING\r\n".to_vec(), 1234, true);
        tokio::time::sleep(Duration::from_millis(80)).await;

        let writes = written.lock().unwrap().clone();
        assert_eq!(writes.len(), 2);
        assert_eq!(writes[0][0], "PONG\r\n");
        assert_eq!(writes[1][0], json!([0x4F, 0x4B]));

        let mut saw_log = false;
        while let Ok(ev) = out_rx.try_recv() {
            if let HostPluginOutput::Log { message, .. } = ev {
                if message.contains("origin=https://example.com:8443 len=4 idx=1") {
                    saw_log = true;
                }
            }
        }
        assert!(saw_log);

        host.dispose().await;
        rpc_task.abort();
    }
}
