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
use rquickjs::context::EvalOptions;
use rquickjs::promise::PromiseState;
use rquickjs::qjs;

#[link(wasm_import_module = "harness")]
unsafe extern "C" {
    fn tool_start(name: *const u8, name_len: usize, input: *const u8, input_len: usize) -> i32;
    fn tool_resume(input: *const u8, input_len: usize) -> i32;
    fn tool_next(output: *mut u8, capacity: usize) -> i32;
    fn emit(kind: i32, payload: *const u8, payload_len: usize) -> i32;
}

/// The `emit` kind that adds the host's notice that queued Promise continuations were discarded.
/// The prelude emits the other kinds: text (0), an image (1), the return value (2) and a
/// `console` line (4).
const EMIT_DISCARDED_JOBS: i32 = 3;

/// The program runs as the body of an async function whose parameters are the globals, inside a
/// block of its own so that its declarations shadow them. The opening shares the program's first
/// line.
const OPENING: &str = "(async function(tools,callTool,text,image,console,exit){\"use strict\";{";
const CLOSING: &str = "\n}})";

/// The file the program's stack traces name.
const PROGRAM_FILE: &str = "eval_script";

#[unsafe(no_mangle)]
pub extern "C" fn allocate(len: usize) -> *mut u8 {
    Box::into_raw(vec![0u8; len].into_boxed_slice()) as *mut u8
}

/// # Safety
/// `ptr` must be an unreleased buffer returned by allocate/run_v3, with its exact length.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn release(ptr: *mut u8, len: usize) {
    drop(unsafe { Box::from_raw(std::ptr::slice_from_raw_parts_mut(ptr, len)) });
}

type SavedValue = Persistent<Value<'static>>;
type Rejections = Rc<RefCell<Vec<(SavedValue, SavedValue)>>>;

/// Run one queued job. Returns whether it succeeded; if not, its exception is pending in `cx`.
/// `Ctx::drain_jobs` would run them all, and so more than the bound on them.
fn run_job(cx: &Ctx<'_>) -> bool {
    let mut ran = std::ptr::null_mut();
    // SAFETY: `cx` keeps its runtime alive and locked, and nothing keeps `ran`.
    let status =
        unsafe { qjs::JS_ExecutePendingJob(qjs::JS_GetRuntime(cx.as_raw().as_ptr()), &mut ran) };
    status >= 0
}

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

/// `json` with every escape of half a surrogate pair replaced by U+FFFD.
fn repair(json: String) -> String {
    let unit = |at: usize| {
        let digits = json.get(at..at + 6)?.strip_prefix("\\u")?;
        u16::from_str_radix(digits, 16).ok()
    };
    let mut repaired = String::with_capacity(json.len());
    let mut rest = 0;
    while let Some(found) = json[rest..].find('\\') {
        let at = rest + found;
        repaired.push_str(&json[rest..at]);
        let len = match (unit(at), unit(at + 6)) {
            (Some(0xD800..=0xDBFF), Some(0xDC00..=0xDFFF)) => 12,
            (Some(0xD800..=0xDFFF), _) => {
                repaired.push(char::REPLACEMENT_CHARACTER);
                rest = at + 6;
                continue;
            }
            _ => 2,
        };
        repaired.push_str(&json[at..at + len]);
        rest = at + len;
    }
    repaired.push_str(&json[rest..]);
    repaired
}

/// Report that Promise continuations still queued when the program returned will never run.
fn discard_jobs() {
    unsafe { emit(EMIT_DISCARDED_JOBS, std::ptr::null(), 0) };
}

fn evaluate(payload: &serde_json::Value, memory: usize) -> Result<(), String> {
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
    let outcome = drive(&rt, &context, payload, &rejected, &rejection_overflow);
    rt.set_host_promise_rejection_tracker(None);
    rejected.borrow_mut().clear();
    outcome
}

fn drive(
    rt: &Runtime,
    context: &Context,
    payload: &serde_json::Value,
    rejected: &Rejections,
    rejection_overflow: &Rc<RefCell<bool>>,
) -> Result<(), String> {
    let bridge_bytes = payload["bridge_bytes"].as_u64().ok_or("missing bridge limit")? as usize;
    let max_jobs = payload["max_jobs"].as_u64().ok_or("missing job limit")? as usize;
    let source = payload["source"].as_str().ok_or("missing source")?;
    let (api, main) = context.with(|cx| {
        let start = Function::new(cx.clone(), |name: String, input: String| -> i32 {
            unsafe { tool_start(name.as_ptr(), name.len(), input.as_ptr(), input.len()) }
        })
        .map_err(|e| e.to_string())?;
        let emit = Function::new(cx.clone(), |kind: i32, payload: String| -> i32 {
            unsafe { emit(kind, payload.as_ptr(), payload.len()) }
        })
        .map_err(|e| e.to_string())?;
        let resume = Function::new(cx.clone(), |input: String| -> i32 {
            unsafe { tool_resume(input.as_ptr(), input.len()) }
        })
        .map_err(|e| e.to_string())?;
        let is_promise = Function::new(cx.clone(), |value: Value<'_>| value.is_promise())
            .map_err(|e| e.to_string())?;
        let repair = Function::new(cx.clone(), repair).map_err(|e| e.to_string())?;
        let factory = cx
            .eval_with_options::<Function, _>(include_str!("prelude.js"), file("prelude"))
            .map_err(|e| e.to_string())?;
        let (tools, limits) = (payload["tools"].to_string(), payload["limits"].to_string());
        let api: Object = factory
            .call((start, resume, emit, is_promise, repair, tools, limits))
            .map_err(|e| e.to_string())?;
        // A separate eval gives user code no lexical access to the helper closure.
        let function = cx
            .eval_with_options::<Function, _>(
                format!("{OPENING}{source}{CLOSING}"),
                file(PROGRAM_FILE),
            )
            .map_err(|e| describe(&cx, &api, e))?;
        let main: Promise = api
            .get::<_, Function>("run")
            .and_then(|run| run.call((function,)))
            .map_err(|e| describe(&cx, &api, e))?;
        Ok::<_, String>((Persistent::save(&cx, api), Persistent::save(&cx, main)))
    })?;
    let mut jobs = 0;
    let mut response = vec![0u8; bridge_bytes];
    // After exit(), the program has ended, however much of it is left to unwind.
    let exited = || {
        context.with(|cx| {
            let api = api.clone().restore(&cx).map_err(|e| e.to_string())?;
            api.get::<_, Function>("exited")
                .and_then(|exited| exited.call::<_, bool>(()))
                .map_err(|e| describe(&cx, &api, e))
        })
    };
    // A failure that exit() caused, by unwinding user code the host ran, ends the run instead.
    let unless_exited = |error: String| if exited()? { Ok(()) } else { Err(error) };
    loop {
        if exited()? {
            return Ok(());
        }
        if *rejection_overflow.borrow() {
            return Err("Unhandled Promise rejection count exceeds bound".into());
        }
        let jobs_pending = rt.is_job_pending();
        let completed = match context.with(|cx| {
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
                        discard_jobs();
                    }
                    api.get::<_, Function>("finish")
                        .and_then(|finish| finish.call::<_, ()>((value,)))
                        .map(Some)
                        .map_err(|e| describe(&cx, &api, e))
                }
            }
        }) {
            Ok(completed) => completed,
            Err(error) => return unless_exited(error),
        };
        if completed.is_some() {
            // Getters and toJSON can reject Promises while the return value is serialized.
            let rejections = context.with(|cx| {
                let api = api.clone().restore(&cx).map_err(|e| e.to_string())?;
                check_rejections(&cx, &api, rejected, rejection_overflow)
            });
            if let Err(error) = rejections {
                return unless_exited(error);
            }
            // Serializing it may also queue jobs, which are reported without running more code.
            if !jobs_pending && rt.is_job_pending() {
                discard_jobs();
            }
            return Ok(());
        }
        if rt.is_job_pending() {
            jobs += 1;
            if jobs > max_jobs {
                return Err(format!("Promise job count exceeds bound ({max_jobs})"));
            }
            context.with(|cx| {
                if run_job(&cx) {
                    return Ok(());
                }
                let api = api.clone().restore(&cx).unwrap();
                Err(describe(&cx, &api, rquickjs::Error::Exception))
            })?;
            continue;
        }
        let pending = context.with(|cx| {
            let api = api.clone().restore(&cx).map_err(|e| e.to_string())?;
            api.get::<_, Function>("pending")
                .and_then(|count| count.call::<_, usize>(()))
                .map_err(|e| describe(&cx, &api, e))
        })?;
        if pending == 0 {
            // What rejected may be why nothing settles the promise.
            context.with(|cx| {
                let api = api.clone().restore(&cx).map_err(|e| e.to_string())?;
                check_rejections(&cx, &api, rejected, rejection_overflow)
            })?;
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

/// Options to evaluate a script that stack traces name `name`.
fn file(name: &str) -> EvalOptions {
    let mut options = EvalOptions::default();
    options.filename = Some(name.into());
    options
}

/// `description` with each column on the program's first line counted from the start of the
/// program, not of the [`OPENING`] before it. A position within the opening, such as the start
/// of the block QuickJS attributes a first statement to, is the program's first column.
fn program_columns(description: &str) -> String {
    let first_line = format!("{PROGRAM_FILE}:1:");
    let mut fixed = String::with_capacity(description.len());
    let mut rest = description;
    while let Some(at) = rest.find(&first_line) {
        let (before, after) = rest.split_at(at + first_line.len());
        fixed.push_str(before);
        let digits = after.bytes().take_while(u8::is_ascii_digit).count();
        match after[..digits].parse::<usize>() {
            Ok(column) => fixed.push_str(&column.saturating_sub(OPENING.len()).max(1).to_string()),
            Err(_) => fixed.push_str(&after[..digits]),
        }
        rest = &after[digits..];
    }
    fixed.push_str(rest);
    fixed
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

/// Version 3 of the host–guest protocol: its imports, its payload, and its JSON envelope. The
/// output reaches the host through `emit` as the program runs, so the envelope says only whether
/// the run succeeded.
///
/// # Safety
/// `ptr..ptr+len` must contain a live source buffer allocated in this guest memory.
#[unsafe(export_name = "run_v3")]
pub unsafe extern "C" fn run(ptr: *const u8, len: usize, memory: usize) -> u64 {
    let bytes = unsafe { std::slice::from_raw_parts(ptr, len) };
    let outcome = match serde_json::from_slice::<serde_json::Value>(bytes) {
        Ok(payload) => match evaluate(&payload, memory) {
            Ok(()) => serde_json::json!({"ok":true}),
            Err(error) => {
                let cap = payload["diagnostic_bytes"].as_u64().unwrap_or(0) as usize;
                serde_json::json!({"ok":false,"error":truncated(program_columns(&error), cap)})
            }
        },
        Err(error) => serde_json::json!({"ok":false,"error":truncated(error.to_string(), 256)}),
    };
    let encoded = outcome.to_string().into_bytes().into_boxed_slice();
    let len = encoded.len();
    let ptr = Box::into_raw(encoded) as *mut u8 as u32;
    ((ptr as u64) << 32) | len as u64
}
