use anyhow::Result;
use anyhow::anyhow;
use anyhow::ensure;
use harness_core::ToolError;
use harness_core::ToolValue;
use serde_json::Value;
use wasmtime::Caller;
use wasmtime::Extern;
use wasmtime::Linker;
use wasmtime::Memory;

use super::Completion;
use super::HostState;
use super::PendingCalls;
use super::Waiting;
use crate::MAX_NAME_BYTES;
use crate::bounded::BoundedBuffer;
use crate::bounded::ByteCounter;
use crate::bounded::truncated;
use crate::depth::MAX_DEPTH;
use crate::depth::tool_value_fits;
use crate::output::ImageError;
use crate::output::Refused;
use crate::output::validated_image;

/// Added to the output, at most once, when the program returned with Promise continuations still
/// queued, which never run.
const DISCARDED_JOBS: &str =
    "Code mode: discarded queued Promise continuations after top-level settlement.";

fn memory(caller: &mut Caller<'_, HostState>) -> Result<Memory> {
    caller
        .get_export("memory")
        .and_then(Extern::into_memory)
        .ok_or_else(|| anyhow!("guest memory missing"))
}

/// The UTF-8 text at `ptr..ptr + len` in guest memory.
fn read(caller: &mut Caller<'_, HostState>, ptr: i32, len: usize) -> Result<String> {
    let mut bytes = vec![0u8; len];
    memory(caller)?.read(&*caller, ptr as usize, &mut bytes)?;
    Ok(String::from_utf8(bytes)?)
}

/// Link the guest's `harness` imports: `tool_start` makes a tool call and returns its id, 0 if it
/// waits to start, or a negative code the prelude names; `tool_resume` starts the oldest waiting
/// call if there is room for it; `tool_next` waits for the next finished call and writes its
/// result into the guest's buffer; `emit` adds to the output, or returns a negative code. A
/// failure of any is a fault in the guest and ends the run.
pub(super) fn install(linker: &mut Linker<HostState>) -> Result<()> {
    linker.func_wrap(
        "harness",
        "emit",
        |mut caller: Caller<'_, HostState>, kind: i32, ptr: i32, len: i32| {
            emit(&mut caller, kind, ptr, len).map_err(|error| host_error(&caller, error))
        },
    )?;
    linker.func_wrap_async(
        "harness",
        "tool_start",
        |mut caller: Caller<'_, HostState>,
         (name_ptr, name_len, input_ptr, input_len): (i32, i32, i32, i32)| {
            Box::new(async move {
                start(&mut caller, (name_ptr, name_len), (input_ptr, input_len))
                    .map_err(|error| host_error(&caller, error))
            })
        },
    )?;
    linker.func_wrap(
        "harness",
        "tool_resume",
        |mut caller: Caller<'_, HostState>, input_ptr: i32, input_len: i32| {
            resume(&mut caller, (input_ptr, input_len)).map_err(|error| host_error(&caller, error))
        },
    )?;
    linker.func_wrap_async(
        "harness",
        "tool_next",
        |mut caller: Caller<'_, HostState>, (out_ptr, out_cap): (i32, i32)| {
            Box::new(async move {
                let result = async {
                    ensure!(
                        out_ptr >= 0
                            && out_cap > 0
                            && out_cap as usize == caller.data().config.max_bridge_bytes,
                        "invalid completion buffer"
                    );
                    let mut pending = caller.data().pending.clone().lock_owned().await;
                    let completion = pending
                        .running
                        .join_next()
                        .await
                        .ok_or_else(|| anyhow!("no tool call is in flight"))?
                        .map_err(|e| anyhow!("a tool call's task failed: {e}"))?;
                    let encoded = deliver(caller.data_mut(), completion)?;
                    memory(&mut caller)?.write(&mut caller, out_ptr as usize, &encoded)?;
                    Ok(encoded.len() as i32)
                }
                .await;
                result.map_err(|error| host_error(&caller, error))
            })
        },
    )?;
    Ok(())
}

/// Make the call to the tool named at `name` with the arguments at `input`, both `(pointer,
/// length)` in guest memory, and return its id. A call that would take the calls running past
/// [`VmLimits::max_in_flight`](crate::VmLimits::max_in_flight) or
/// [`VmLimits::max_in_flight_bytes`](crate::VmLimits::max_in_flight_bytes), or that follows a call
/// still waiting, waits instead: it returns 0, and the guest keeps its arguments until [`resume`]
/// starts it. A call the program may not make is refused with a negative code.
fn start(caller: &mut Caller<'_, HostState>, name: (i32, i32), input: (i32, i32)) -> Result<i32> {
    let ((name_ptr, name_len), (input_ptr, input_len)) = (name, input);
    ensure!(
        name_ptr >= 0 && name_len >= 0 && input_ptr >= 0 && input_len >= 0,
        "invalid guest pointer"
    );
    let (name_len, input_len) = (name_len as usize, input_len as usize);
    if name_len > MAX_NAME_BYTES {
        return Ok(-1);
    }
    let name = read(caller, name_ptr, name_len)?;
    let state = caller.data();
    if !state.allowed.contains(&name) {
        return Ok(-1);
    }
    if state.calls >= state.config.max_calls {
        return Ok(-3);
    }
    let argument_bytes = input_len + name_len;
    if argument_bytes > state.config.max_in_flight_bytes {
        return Ok(-4);
    }
    let pending = state.pending.clone();
    let mut pending = pending.try_lock().expect("one host call runs at a time");
    let starts = pending.waiting.is_empty() && fits(state, &pending, argument_bytes);
    let input_text = read(caller, input_ptr, input_len)?;
    let Ok(input) = serde_json::from_str::<Value>(&input_text) else {
        return Ok(-5);
    };
    let state = caller.data_mut();
    state.calls += 1;
    let call = Waiting { id: state.calls, name, argument_bytes };
    if !starts {
        pending.waiting.push_back(call);
        return Ok(0);
    }
    let id = call.id;
    launch(state, &mut pending, call, input);
    Ok(id as i32)
}

/// Start the oldest waiting call, whose arguments the guest passes at `input`, `(pointer,
/// length)` in guest memory, and return its id; or return 0 while the calls running leave no
/// room for it.
fn resume(caller: &mut Caller<'_, HostState>, (input_ptr, input_len): (i32, i32)) -> Result<i32> {
    ensure!(input_ptr >= 0 && input_len >= 0, "invalid guest pointer");
    let state = caller.data();
    let pending = state.pending.clone();
    let mut pending = pending.try_lock().expect("one host call runs at a time");
    let next = pending.waiting.front().ok_or_else(|| anyhow!("no tool call is waiting"))?;
    if !fits(state, &pending, next.argument_bytes) {
        return Ok(0);
    }
    ensure!(
        input_len as usize + next.name.len() == next.argument_bytes,
        "the arguments are not the waiting call's"
    );
    let input = serde_json::from_str::<Value>(&read(caller, input_ptr, input_len as usize)?)
        .map_err(|_| anyhow!("the waiting call's arguments are not valid JSON"))?;
    let call = pending.waiting.pop_front().expect("a call is waiting");
    let id = call.id;
    launch(caller.data_mut(), &mut pending, call, input);
    Ok(id as i32)
}

/// Whether a call with `argument_bytes` of arguments may start beside the calls running.
fn fits(state: &HostState, pending: &PendingCalls, argument_bytes: usize) -> bool {
    pending.running.len() < state.config.max_in_flight
        && argument_bytes <= state.config.max_in_flight_bytes - state.argument_bytes
}

/// Run `call` with `input` as its own task.
fn launch(state: &mut HostState, pending: &mut PendingCalls, call: Waiting, input: Value) {
    let Waiting { id, name, argument_bytes } = call;
    state.argument_bytes += argument_bytes;
    let (cx, tools) = (state.cx.clone(), state.tools.clone());
    pending.running.spawn(async move {
        let result = cx.invoke_tool(tools, &name, input).await;
        Completion { id, argument_bytes, result }
    });
}

/// Add the `kind` of output at `ptr..ptr + len` in guest memory: text (0), an image (1), the
/// program's return value (2) or a `console` line (4), each as JSON, or the notice of discarded
/// Promise continuations (3). Output beyond the limits is refused with a negative code, without
/// reading it.
fn emit(caller: &mut Caller<'_, HostState>, kind: i32, ptr: i32, len: i32) -> Result<i32> {
    ensure!(ptr >= 0 && len >= 0, "invalid guest pointer");
    if kind == 3 {
        caller
            .data()
            .output
            .lock()
            .expect("no run panics holding its output")
            .notice(DISCARDED_JOBS);
        return Ok(0);
    }
    // JSON escaping only lengthens a value, so a payload longer than the limit cannot fit.
    if len as usize > caller.data().config.max_output_bytes {
        return Ok(-1);
    }
    let Ok(value) = serde_json::from_str::<Value>(&read(caller, ptr, len as usize)?) else {
        return Ok(-4);
    };
    let state = caller.data();
    let mut output = state.output.lock().expect("no run panics holding its output");
    let text = |value: Value| match value {
        Value::String(text) => text,
        value => value.to_string(),
    };
    let added = match kind {
        0 | 2 => output.add_text(text(value)),
        4 => output.log(text(value)),
        // Counted before decoding, so a program over the limit cannot make the host decode more.
        1 if output.images() >= state.config.max_images => return Ok(-2),
        1 => match validated_image(&value, &state.config) {
            Ok(image) => output.add_image(image),
            Err(ImageError::Invalid) => return Ok(-3),
            Err(ImageError::TooLarge) => return Ok(-5),
        },
        _ => return Ok(-4),
    };
    Ok(match added {
        Ok(()) => 0,
        Err(Refused::Bytes) => -1,
        Err(Refused::Images) => -2,
        Err(Refused::Items) => -6,
    })
}

fn host_error(caller: &Caller<'_, HostState>, error: anyhow::Error) -> wasmtime::Error {
    let diagnostic =
        truncated(format_args!("{error:#}"), caller.data().config.max_diagnostic_bytes);
    wasmtime::Error::msg(diagnostic)
}

/// Encode a finished call's result for the guest. A result too large for the bridge, or that a
/// program cannot receive, is delivered as an error instead.
fn deliver(state: &mut HostState, completion: Completion) -> Result<Vec<u8>> {
    let Completion { id, argument_bytes, result } = completion;
    state.argument_bytes -= argument_bytes;
    let result = bounded_depth(result);
    let (cap, diagnostics) = (state.config.max_bridge_bytes, state.config.max_diagnostic_bytes);
    encode(id, result, cap, diagnostics).or_else(|error| {
        let message = truncated(format_args!("{error:#}"), diagnostics);
        encode(id, Err(ToolError::message(message)), cap, diagnostics)
    })
}

/// `result`, or an error if its value nests too deep to be serialized. That value is leaked:
/// dropping it recurses too.
fn bounded_depth(result: Result<ToolValue, ToolError>) -> Result<ToolValue, ToolError> {
    let (value, what) = match &result {
        Ok(value) => (value, "result"),
        Err(ToolError::Failed(value)) => (value, "failure value"),
        Err(ToolError::Cancelled(_)) => return result,
    };
    if tool_value_fits(value, MAX_DEPTH) {
        return result;
    }
    let error = format!("the tool's {what} nests more than {MAX_DEPTH} levels deep");
    std::mem::forget(result);
    Err(ToolError::message(error))
}

fn encode(
    id: u32,
    result: Result<ToolValue, ToolError>,
    cap: usize,
    diagnostics: usize,
) -> Result<Vec<u8>> {
    #[derive(serde::Serialize)]
    struct Success {
        id: u32,
        ok: bool,
        value: Value,
    }
    #[derive(serde::Serialize)]
    struct Failure<'a> {
        id: u32,
        ok: bool,
        error: &'a str,
        value: Value,
    }
    let mut encoded = BoundedBuffer { bytes: Vec::new(), cap };
    match result {
        Ok(value) => {
            let value =
                value.to_json().map_err(|e| anyhow!("the tool's result is not JSON: {e}"))?;
            // The envelope around the value takes at most 64 bytes.
            let mut counter = ByteCounter { remaining: cap.saturating_sub(64), written: 0 };
            serde_json::to_writer(&mut counter, &value).map_err(|_| {
                anyhow!("the tool's result exceeds the bridge limit of {cap} bytes")
            })?;
            let envelope = Success { id, ok: true, value };
            serde_json::to_writer(&mut encoded, &envelope)?;
        }
        Err(error) => {
            let message = truncated(format_args!("{error}"), cap.min(diagnostics));
            // A failure's value goes with its message when the bridge has room for both.
            let value = match &error {
                ToolError::Failed(value) => value.to_json().unwrap_or(Value::Null),
                ToolError::Cancelled(_) => Value::Null,
            };
            let room = cap.saturating_sub(message.len() * 6 + 64);
            let mut counter = ByteCounter { remaining: room, written: 0 };
            let value = if serde_json::to_writer(&mut counter, &value).is_ok() {
                value
            } else {
                Value::Null
            };
            let failure = Failure { id, ok: false, error: &message, value };
            serde_json::to_writer(&mut encoded, &failure)?;
        }
    }
    Ok(encoded.bytes)
}
