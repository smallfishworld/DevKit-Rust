use anyhow::{anyhow, Result};
use rquickjs::{Context, Function, Runtime};
use serde_json::Value;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const DEFAULT_MEMORY_LIMIT: usize = 16 * 1024 * 1024;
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
}
