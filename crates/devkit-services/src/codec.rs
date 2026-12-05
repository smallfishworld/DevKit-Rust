use crate::{BoxFuture, ToolService};
use anyhow::{anyhow, Result};
use devkit_core::codec::{gbk_decode, gbk_encode};
use serde_json::Value;

pub struct CodecService;

impl ToolService for CodecService {
    fn invoke<'a>(
        &'a self,
        _panel_id: &'a str,
        action: &'a str,
        payload: Value,
    ) -> BoxFuture<'a, Result<Value>> {
        Box::pin(async move {
            match action {
                "gbk:encode" => {
                    let text = payload
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    Ok(serde_json::to_value(gbk_encode(text))?)
                }
                "gbk:decode" => {
                    let hex = payload
                        .get("hex")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    Ok(serde_json::to_value(gbk_decode(hex))?)
                }
                _ => Err(anyhow!("codec 服务未知操作: {action}")),
            }
        })
    }
}
