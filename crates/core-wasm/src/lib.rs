//! 浏览器侧入口：把 `app-core` 的纯逻辑以**一段 JSON 进、一段 JSON 出**的方式暴露给 JS。
//!
//! 不用 wasm-bindgen：本机没有对应 CLI，而这里只需要一个稳定的字节通道。
//! 约定（与 app/js/core.js 一致）：
//!   - `dgm_alloc(len)` 申请输入缓冲；JS 写入后调 `dgm_call(ptr, len)`；
//!   - 返回值是 `(ptr << 32) | len` 的 u64，JS 读出 UTF-8 JSON 后调 `dgm_free_result`；
//!   - 请求形如 `{"op":"convert","from":"mermaid","to":"dot","body":"..."}`，
//!     响应永远是 `{"ok":true,...}` 或 `{"ok":false,"error":"..."}`。
//!
//! 实现细节：响应由 `serde_json::to_string` **直接流式**产出，不再经过 `Value` 中转 ——
//! 在 wasm32 上把 `FormatInfo` 这类结构先转成 `Value` 会触发一次不可复现的 trap，
//! 而流式序列化没有这个问题（2026-11-12 实测）。

use std::alloc::{alloc, dealloc, Layout};
use std::slice;

use app_ipc::FormatId;
use serde_json::to_string;

fn fid(s: &str) -> Result<FormatId, String> {
    match s {
        "mermaid" => Ok(FormatId::Mermaid),
        "dot" => Ok(FormatId::Dot),
        "d2" => Ok(FormatId::D2),
        "drawio" => Ok(FormatId::Drawio),
        "excalidraw" => Ok(FormatId::Excalidraw),
        "plantuml" => Ok(FormatId::PlantUml),
        other => Err(format!("未知格式：{other}")),
    }
}

fn ser<T: serde::Serialize>(v: &T) -> Result<String, String> {
    to_string(v).map_err(|e| e.to_string())
}

/// 把 `{"a":...}` 这样的片段并进统一响应。
fn ok(fields: String) -> String {
    let body = fields.trim();
    if body.len() >= 2 && body.starts_with('{') && body.ends_with('}') {
        format!("{{\"ok\":true,{}", &body[1..])
    } else {
        "{\"ok\":true}".to_string()
    }
}

fn err(e: String) -> String {
    format!("{{\"ok\":false,\"error\":{}}}", to_string(&e).unwrap_or_else(|_| "\"error\"".into()))
}

fn handle(req: &serde_json::Value) -> Result<String, String> {
    let op = req.get("op").and_then(|v| v.as_str()).unwrap_or("");
    let body = || req.get("body").and_then(|v| v.as_str()).unwrap_or("");
    let fmt = || fid(req.get("format").and_then(|v| v.as_str()).unwrap_or(""));
    match op {
        "platform_info" => Ok(format!(
            "{{\"formats\":{},\"palettes\":{}}}",
            ser(&app_core::format::registry())?,
            ser(&app_core::palette::infos())?
        )),
        "formats" => Ok(format!("{{\"formats\":{}}}", ser(&app_core::format::registry())?)),
        "palettes" => Ok(format!("{{\"palettes\":{}}}", ser(&app_core::palette::infos())?)),
        "default_body" => {
            let f = fmt()?;
            Ok(format!("{{\"body\":{}}}", ser(&app_core::format::default_body(f))?))
        }
        // 打开文件时按内容确证格式（桌面端 `document::from_path` 同源）；
        // 认不出回 null，由调用方回退扩展名，绝不猜。
        "sniff" => {
            let f = app_core::format::sniff(body());
            Ok(format!(
                "{{\"format\":{}}}",
                match f {
                    Some(f) => ser(&f.as_str())?,
                    None => "null".to_string(),
                }
            ))
        }
        "convert_targets" => {
            let f = fmt()?;
            Ok(format!("{{\"targets\":{}}}", ser(&app_core::format::convert_targets(f))?))
        }
        "issues" => {
            let f = fmt()?;
            Ok(format!("{{\"issues\":{}}}", ser(&app_core::lint::issues(f, body()))?))
        }
        "outline" => {
            let f = fmt()?;
            Ok(format!("{{\"groups\":{}}}", ser(&app_core::outline::outline(f, body()))?))
        }
        "scope" => {
            let f = fmt()?;
            let line = req.get("line").and_then(|v| v.as_u64()).unwrap_or(1) as u32;
            Ok(format!("{{\"scope\":{}}}", ser(&app_core::scope::current_scope(f, body(), line))?))
        }
        "format_body" => {
            let f = fmt()?;
            let out = app_core::formatter::format_body(f, body());
            Ok(format!("{{\"changed\":{},\"body\":{}}}", out.changed, ser(&out.body)?))
        }
        "context_file" => {
            let path = req.get("path").and_then(|v| v.as_str()).unwrap_or("");
            let name = req.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let b64 = req.get("bytes").and_then(|v| v.as_str()).unwrap_or("");
            use base64::Engine as _;
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(b64)
                .map_err(|e| format!("bytes 不是合法 base64：{e}"))?;
            let f = app_core::context_file::from_bytes(path, name, &bytes)?;
            Ok(format!("{{\"file\":{}}}", ser(&f)?))
        }
        "palette_apply" => {
            let r: app_ipc::PaletteApplyReq = serde_json::from_value(
                req.get("req").cloned().unwrap_or(serde_json::Value::Null),
            )
            .map_err(|e| format!("配色请求不合法：{e}"))?;
            let res = app_core::palette::apply(&r.body, r.format, &r.palette, r.dark, r.edges, r.mode)?;
            Ok(format!("{{\"result\":{}}}", ser(&res)?))
        }
        "palette_clear" => {
            let r: app_ipc::PaletteClearReq = serde_json::from_value(
                req.get("req").cloned().unwrap_or(serde_json::Value::Null),
            )
            .map_err(|e| format!("配色请求不合法：{e}"))?;
            let res = app_core::palette::clear(&r.body, r.format);
            Ok(format!("{{\"result\":{}}}", ser(&res)?))
        }
        "palette_probe" => {
            let r: app_ipc::PaletteClearReq = serde_json::from_value(
                req.get("req").cloned().unwrap_or(serde_json::Value::Null),
            )
            .map_err(|e| format!("配色请求不合法：{e}"))?;
            let res = app_core::palette::probe(&r.body, r.format);
            Ok(format!("{{\"result\":{}}}", ser(&res)?))
        }
        "palette_scan" => {
            let r: app_ipc::PaletteClearReq = serde_json::from_value(
                req.get("req").cloned().unwrap_or(serde_json::Value::Null),
            )
            .map_err(|e| format!("配色请求不合法：{e}"))?;
            let res = app_core::palette::scan(&r.body, r.format);
            Ok(format!("{{\"result\":{}}}", ser(&res)?))
        }
        "palette_annotate" => {
            let r: app_ipc::PaletteClearReq = serde_json::from_value(
                req.get("req").cloned().unwrap_or(serde_json::Value::Null),
            )
            .map_err(|e| format!("配色请求不合法：{e}"))?;
            let res = app_core::palette::annotate(&r.body, r.format, r.dark);
            Ok(format!("{{\"result\":{}}}", ser(&res)?))
        }
        "folder" => {
            let v = req.get("value").cloned().unwrap_or(serde_json::Value::Null);
            Ok(format!("{{\"folder\":{}}}", ser(&app_core::cloudmap::folder_of(&v))?))
        }
        "account" => {
            let v = req.get("value").cloned().unwrap_or(serde_json::Value::Null);
            Ok(format!("{{\"account\":{}}}", ser(&app_core::cloudmap::account_of(&v))?))
        }
        "gateway_model" => {
            let v = req.get("value").cloned().unwrap_or(serde_json::Value::Null);
            Ok(format!("{{\"model\":{}}}", ser(&app_core::cloudmap::gateway_model_of(&v))?))
        }
        "cloud_doc" => {
            let v = req.get("value").cloned().unwrap_or(serde_json::Value::Null);
            Ok(format!("{{\"doc\":{}}}", ser(&app_core::cloudmap::doc_of(&v))?))
        }
        "build_messages" => {
            let format = fid(req.get("format").and_then(|v| v.as_str()).unwrap_or(""))?;
            let intent: app_ipc::AiIntent = serde_json::from_value(
                req.get("intent").cloned().unwrap_or(serde_json::Value::String("generate".into())),
            )
            .map_err(|e| format!("intent 不是合法值：{e}"))?;
            let prompt = req.get("prompt").and_then(|v| v.as_str()).unwrap_or("");
            let context = req.get("context").and_then(|v| v.as_str());
            let images: Vec<String> = serde_json::from_value(req.get("images").cloned().unwrap_or(serde_json::json!([])))
                .map_err(|e| e.to_string())?;
            let history: Vec<app_ipc::AiTurn> = serde_json::from_value(req.get("history").cloned().unwrap_or(serde_json::json!([])))
                .map_err(|e| e.to_string())?;
            let files: Vec<app_ipc::AiContextFile> = serde_json::from_value(req.get("files").cloned().unwrap_or(serde_json::json!([])))
                .map_err(|e| e.to_string())?;
            let msgs = ai_prompt::build_messages_with_history_images(format, intent, prompt, context, &images, &history, &files);
            Ok(format!("{{\"messages\":{}}}", ser(&msgs)?))
        }
        "convert" => {
            let from = fid(req.get("from").and_then(|v| v.as_str()).unwrap_or(""))?;
            let to = fid(req.get("to").and_then(|v| v.as_str()).unwrap_or(""))?;
            let source = body();
            // 与桌面端 `convert_text` 同一契约：先问 plan()，纯 Rust 方向直接产出正文；
            // 引擎方向回 `engine` + 空正文 + 原因，让前端转交承载页 —— 别把
            // 「不是 Rust 的活」当成错误（否则界面拿不到 engine，只能猜）。
            let plan = app_core::convert::plan_for_source(from, to, source)?;
            if matches!(plan.engine, app_core::convert::Engine::Rust) {
                let c = app_core::convert::convert(from, to, source)?;
                Ok(format!(
                    "{{\"engine\":\"rust\",\"body\":{},\"notes\":{}}}",
                    ser(&c.body)?,
                    ser(&c.notes)?
                ))
            } else {
                Ok(format!(
                    "{{\"engine\":{},\"body\":\"\",\"notes\":{}}}",
                    ser(&plan.engine.id())?,
                    ser(&[plan.reason])?
                ))
            }
        }
        other => Err(format!("未知 op：{other}")),
    }
}

#[no_mangle]
pub extern "C" fn dgm_alloc(len: usize) -> *mut u8 {
    if len == 0 {
        return std::ptr::null_mut();
    }
    unsafe { alloc(Layout::from_size_align(len, 1).expect("合法布局")) }
}

/// 归还 `dgm_alloc` 的缓冲（JS 拷贝完输入后调用）。
#[no_mangle]
pub extern "C" fn dgm_free(ptr: *mut u8, len: usize) {
    if ptr.is_null() || len == 0 {
        return;
    }
    unsafe { dealloc(ptr, Layout::from_size_align(len, 1).expect("合法布局")) }
}

/// 处理一次请求；返回值高 32 位是结果指针、低 32 位是字节数。
#[no_mangle]
pub extern "C" fn dgm_call(ptr: *const u8, len: usize) -> u64 {
    let req: serde_json::Value = if ptr.is_null() || len == 0 {
        serde_json::Value::Null
    } else {
        serde_json::from_slice(unsafe { slice::from_raw_parts(ptr, len) }).unwrap_or(serde_json::Value::Null)
    };
    let out = match handle(&req) {
        Ok(fields) => ok(fields),
        Err(e) => err(e),
    };
    // 用 `Box<[u8]>`（容量恒等于长度）而不是 `Vec` + `mem::forget`：
    // 返回值只带得回长度，`dgm_free_result` 只能按 `(ptr, len)` 重建所有权。
    // 若这里交出的是容量 > 长度的 `Vec`，回收时容量对不上，allocator 直接 trap
    // （`RuntimeError: unreachable`）——而 trap 发生在 free，不在 call，报错还会被
    // 上层当成「转换失败：unreachable」。
    let bytes = out.into_bytes().into_boxed_slice();
    let n = bytes.len();
    let p = Box::into_raw(bytes) as *mut u8;
    ((p as u64) << 32) | n as u64
}

/// 归还 `dgm_call` 的结果缓冲。
#[no_mangle]
pub extern "C" fn dgm_free_result(ptr: *mut u8, len: usize) {
    if ptr.is_null() || len == 0 {
        return;
    }
    // 与 `dgm_call` 的 `Box<[u8]>` 对称：切片 fat pointer 一起重建，容量即 len。
    unsafe { drop(Box::from_raw(std::ptr::slice_from_raw_parts_mut(ptr, len))) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn handle_json(v: serde_json::Value) -> Result<String, String> {
        handle(&v)
    }

    /// 引擎方向必须回 `engine`，而不是把「不是 Rust 的活」当成错误：
    /// 前端按 `engine` 决定把源码交给哪个承载页（与桌面端 `convert_text` 同契约）。
    #[test]
    fn engine_directions_report_engine_without_body() {
        let out = handle_json(serde_json::json!({
            "op": "convert", "from": "mermaid", "to": "drawio",
            "body": "flowchart TD\n    A --> B\n"
        }))
        .unwrap();
        assert!(out.contains(r#""engine":"drawio""#), "{out}");
        assert!(out.contains(r#""body":"""#), "{out}");
        assert!(out.contains("drawio"), "reason 要说明由谁完成：{out}");

        let out = handle_json(serde_json::json!({
            "op": "convert", "from": "d2", "to": "drawio", "body": "a -> b"
        }))
        .unwrap();
        assert!(out.contains(r#""engine":"d2wasm""#), "{out}");
    }

    /// 纯 Rust 方向仍要给出正文，不能被 `plan` 分支吞掉。
    #[test]
    fn rust_directions_still_return_body() {
        let out = handle_json(serde_json::json!({
            "op": "convert", "from": "mermaid", "to": "dot",
            "body": "flowchart TD\n    A --> B\n"
        }))
        .unwrap();
        assert!(out.contains(r#""engine":"rust""#), "{out}");
        assert!(out.contains("digraph G"), "{out}");

        let out = handle_json(serde_json::json!({
            "op": "convert", "from": "dot", "to": "d2", "body": "digraph G { a -> b }"
        }))
        .unwrap();
        assert!(out.contains(r#""engine":"rust""#), "{out}");
    }

    /// 真正做不了的方向（源格式不支持）仍是错误，不能被包成 `engine`。
    #[test]
    fn unsupported_directions_stay_errors() {
        let e = handle_json(serde_json::json!({
            "op": "convert", "from": "dot", "to": "mermaid", "body": "digraph G { a -> b }"
        }))
        .unwrap_err();
        assert!(e.contains("实验方向"), "{e}");
    }

    /// `sniff` 与桌面端 `document::from_path` 同口径：确证内容给格式 id，认不出给 null。
    #[test]
    fn sniff_op_reports_only_confident_formats() {
        let out = handle_json(serde_json::json!({
            "op": "sniff", "body": "@startuml\nA -> B\n@enduml\n"
        }))
        .unwrap();
        assert!(out.contains(r#""format":"plantuml""#), "{out}");

        let out = handle_json(serde_json::json!({
            "op": "sniff", "body": "flowchart TD\n    A --> B\n"
        }))
        .unwrap();
        assert!(out.contains(r#""format":"mermaid""#), "{out}");

        let out = handle_json(serde_json::json!({
            "op": "sniff", "body": "随便一段文字"
        }))
        .unwrap();
        assert!(out.contains(r#""format":null"#), "{out}");
    }
}
