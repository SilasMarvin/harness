use std::cell::RefCell;
use std::rc::Rc;

use rquickjs::Context;
use rquickjs::Ctx;
use rquickjs::Function;
use rquickjs::Object;
use rquickjs::Persistent;
use rquickjs::Promise;
use rquickjs::Runtime;
use rquickjs::Value;
use rquickjs::promise::PromiseState;

#[link(wasm_import_module = "harness")]
unsafe extern "C" {
    fn tool_start(name: *const u8, name_len: usize, input: *const u8, input_len: usize) -> i32;
    fn tool_next(output: *mut u8, capacity: usize) -> i32;
}

#[unsafe(no_mangle)]
pub extern "C" fn allocate(len: usize) -> *mut u8 {
    Box::into_raw(vec![0u8; len].into_boxed_slice()) as *mut u8
}

/// # Safety
/// `ptr` must be an unreleased buffer returned by allocate/run_v1, with its exact length.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn release(ptr: *mut u8, len: usize) {
    drop(unsafe { Box::from_raw(std::ptr::slice_from_raw_parts_mut(ptr, len)) });
}

/// Reported when the script returns with Promise continuations still queued, which never run.
const DISCARDED_JOBS: &str =
    "Code mode: discarded queued Promise continuations after top-level settlement.";

type SavedValue = Persistent<Value<'static>>;
type Rejections = Rc<RefCell<Vec<(SavedValue, SavedValue)>>>;

fn describe<'js>(cx: &Ctx<'js>, api: &Object<'js>, error: rquickjs::Error) -> String {
    let exception = cx.catch();
    api.get::<_, Function>("describe")
        .and_then(|describe| describe.call::<_, String>((exception,)))
        .unwrap_or_else(|_| error.to_string())
}

fn check_rejections<'js>(
    cx: &Ctx<'js>,
    api: &Object<'js>,
    rejected: &Rejections,
    overflow: &Rc<RefCell<bool>>,
) -> Result<(), String> {
    if *overflow.borrow() {
        return Err("Unhandled Promise rejection count exceeds bound".into());
    }
    let rejection = rejected.borrow().first().map(|(_, reason)| reason.clone());
    if let Some(reason) = rejection {
        let reason = reason.restore(cx).map_err(|e| e.to_string())?;
        let message = api
            .get::<_, Function>("describe")
            .and_then(|describe| describe.call::<_, String>((reason,)))
            .map_err(|e| e.to_string())?;
        return Err(format!("Unhandled Promise rejection: {message}"));
    }
    Ok(())
}

fn evaluate(
    payload: &serde_json::Value,
    memory: usize,
    output_cap: usize,
) -> Result<String, String> {
    let rt = Runtime::new().map_err(|e| e.to_string())?;
    rt.set_max_stack_size(payload["qjs_stack"].as_u64().ok_or("missing stack limit")? as usize);
    rt.set_memory_limit(memory);
    let context = Context::full(&rt).map_err(|e| e.to_string())?;
    let rejected: Rejections = Rc::new(RefCell::new(Vec::new()));
    let rejection_overflow = Rc::new(RefCell::new(false));
    let tracked = rejected.clone();
    let overflow = rejection_overflow.clone();
    rt.set_host_promise_rejection_tracker(Some(Box::new(move |cx, promise, reason, handled| {
        let promise = Persistent::save(&cx, promise);
        let mut entries = tracked.borrow_mut();
        if handled {
            entries.retain(|(entry, _)| entry != &promise);
        } else if entries.len() >= 128 {
            *overflow.borrow_mut() = true;
        } else {
            entries.push((promise, Persistent::save(&cx, reason)));
        }
    })));
    let outcome = drive(&rt, &context, payload, output_cap, &rejected, &rejection_overflow);
    rt.set_host_promise_rejection_tracker(None);
    rejected.borrow_mut().clear();
    outcome
}

fn drive(
    rt: &Runtime,
    context: &Context,
    payload: &serde_json::Value,
    output_cap: usize,
    rejected: &Rejections,
    rejection_overflow: &Rc<RefCell<bool>>,
) -> Result<String, String> {
    let bridge_bytes = payload["bridge_bytes"].as_u64().ok_or("missing bridge limit")? as usize;
    let max_jobs = payload["max_jobs"].as_u64().ok_or("missing job limit")? as usize;
    let source = payload["source"].as_str().ok_or("missing source")?;
    let (api, main) = context.with(|cx| {
        let start = Function::new(cx.clone(), |name: String, input: String| -> i32 {
            unsafe { tool_start(name.as_ptr(), name.len(), input.as_ptr(), input.len()) }
        })
        .map_err(|e| e.to_string())?;
        let is_promise = Function::new(cx.clone(), |value: Value<'_>| value.is_promise())
            .map_err(|e| e.to_string())?;
        let content_bytes = Function::new(cx.clone(), |encoded: String| {
            let item: serde_json::Value = serde_json::from_str(&encoded).map_err(|error| {
                rquickjs::Error::new_from_js_message("string", "JSON", error.to_string())
            })?;
            Ok::<_, rquickjs::Error>(item.to_string().len())
        })
        .map_err(|e| e.to_string())?;
        let factory =
            cx.eval::<Function, _>(include_str!("prelude.js")).map_err(|e| e.to_string())?;
        let api: Object = factory
            .call((
                start,
                is_promise,
                content_bytes,
                payload["names"].to_string(),
                output_cap,
                payload["max_blocks"].as_u64().ok_or("missing block limit")? as usize,
                payload["max_images"].as_u64().ok_or("missing image limit")? as usize,
            ))
            .map_err(|e| e.to_string())?;
        // A separate eval gives user code no lexical access to the helper closure.
        let function = cx
            .eval::<Function, _>(format!(
                "(async function(tools,callTool,text,image){{\"use strict\";{source}\n}})"
            ))
            .map_err(|e| describe(&cx, &api, e))?;
        let main: Promise = api
            .get::<_, Function>("run")
            .and_then(|run| run.call((function,)))
            .map_err(|e| describe(&cx, &api, e))?;
        Ok::<_, String>((Persistent::save(&cx, api), Persistent::save(&cx, main)))
    })?;
    let mut jobs = 0;
    let mut response = vec![0u8; bridge_bytes];
    loop {
        if *rejection_overflow.borrow() {
            return Err("Unhandled Promise rejection count exceeds bound".into());
        }
        let jobs_pending = rt.is_job_pending();
        let completed = context.with(|cx| {
            let api = api.clone().restore(&cx).map_err(|e| e.to_string())?;
            let main = main.clone().restore(&cx).map_err(|e| e.to_string())?;
            match main.state() {
                PromiseState::Pending => Ok(None),
                PromiseState::Rejected => {
                    let error = main.result::<Value>().unwrap().unwrap_err();
                    Err(describe(&cx, &api, error))
                }
                PromiseState::Resolved => {
                    check_rejections(&cx, &api, rejected, rejection_overflow)?;
                    let value =
                        main.result::<Value>().unwrap().map_err(|e| describe(&cx, &api, e))?;
                    if jobs_pending {
                        api.get::<_, Function>("discarded_jobs")
                            .and_then(|notice| notice.call::<_, ()>((DISCARDED_JOBS,)))
                            .map_err(|e| describe(&cx, &api, e))?;
                    }
                    api.get::<_, Function>("finish")
                        .and_then(|finish| finish.call::<_, String>((value,)))
                        .map(Some)
                        .map_err(|e| describe(&cx, &api, e))
                }
            }
        })?;
        if let Some(result) = completed {
            // Getters and toJSON can reject Promises while output is serialized.
            context.with(|cx| {
                let api = api.clone().restore(&cx).map_err(|e| e.to_string())?;
                check_rejections(&cx, &api, rejected, rejection_overflow)
            })?;
            // Use the host's content encoding without evaluating user values again.
            let mut items: Vec<serde_json::Value> =
                serde_json::from_str(&result).map_err(|e| e.to_string())?;
            // Serializing user values may itself queue jobs. Report them without running
            // more user code or reserializing getters in QuickJS.
            if !jobs_pending && rt.is_job_pending() {
                let max_blocks =
                    payload["max_blocks"].as_u64().ok_or("missing block limit")? as usize;
                if items.len() >= max_blocks {
                    return Err("Output including discarded-job notice exceeds block bound".into());
                }
                items.push(serde_json::json!({"type":"text","text":DISCARDED_JOBS}));
                if serde_json::to_vec(&items).map_err(|e| e.to_string())?.len() > output_cap {
                    return Err("Output including discarded-job notice exceeds byte bound".into());
                }
            }
            return serde_json::to_string(&items).map_err(|e| e.to_string());
        }
        if rt.is_job_pending() {
            jobs += 1;
            if jobs > max_jobs {
                return Err("Promise job count exceeds bound".into());
            }
            if let Err(error) = rt.execute_pending_job() {
                return Err(error.0.with(|cx| {
                    let api = api.clone().restore(&cx).unwrap();
                    describe(&cx, &api, rquickjs::Error::Exception)
                }));
            }
            continue;
        }
        let pending = context.with(|cx| {
            let api = api.clone().restore(&cx).map_err(|e| e.to_string())?;
            api.get::<_, Function>("pending")
                .and_then(|count| count.call::<_, usize>(()))
                .map_err(|e| describe(&cx, &api, e))
        })?;
        if pending == 0 {
            return Err(
                "The program waits on a Promise that cannot settle; no tool call is in flight"
                    .into(),
            );
        }
        let len = unsafe { tool_next(response.as_mut_ptr(), response.len()) };
        if len < 0 || len as usize > response.len() {
            return Err("Invalid host completion length".into());
        }
        let wire =
            String::from_utf8(response[..len as usize].to_vec()).map_err(|e| e.to_string())?;
        context.with(|cx| {
            let api = api.clone().restore(&cx).map_err(|e| e.to_string())?;
            api.get::<_, Function>("settle")
                .and_then(|settle| settle.call::<_, ()>((wire,)))
                .map_err(|e| describe(&cx, &api, e))
        })?;
    }
}

/// `text` cut at a character boundary to fit `cap` bytes, marked when cut.
fn truncated(mut text: String, cap: usize) -> String {
    const MARK: &str = "… (truncated)";
    if text.len() > cap {
        let mut end = cap.saturating_sub(MARK.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        if cap >= MARK.len() {
            text.push_str(MARK);
        }
    }
    text
}

/// Version 1 of the host–guest protocol, including imports, limits, and JSON envelopes.
///
/// # Safety
/// `ptr..ptr+len` must contain a live source buffer allocated in this guest memory.
#[unsafe(export_name = "run_v1")]
pub unsafe extern "C" fn run(ptr: *const u8, len: usize, memory: usize, output_cap: usize) -> u64 {
    let bytes = unsafe { std::slice::from_raw_parts(ptr, len) };
    let outcome = match serde_json::from_slice::<serde_json::Value>(bytes) {
        Ok(payload) => match evaluate(&payload, memory, output_cap) {
            Ok(result) if result.len() <= output_cap => {
                serde_json::json!({"ok":true,"result":result})
            }
            Ok(_) => serde_json::json!({"ok":false,"error":"guest output exceeds bound"}),
            Err(error) => {
                let cap = payload["diagnostic_bytes"].as_u64().unwrap_or(0) as usize;
                serde_json::json!({"ok":false,"error":truncated(error, cap)})
            }
        },
        Err(error) => serde_json::json!({"ok":false,"error":truncated(error.to_string(), 256)}),
    };
    let encoded = outcome.to_string().into_bytes().into_boxed_slice();
    let len = encoded.len();
    let ptr = Box::into_raw(encoded) as *mut u8 as u32;
    ((ptr as u64) << 32) | len as u64
}
