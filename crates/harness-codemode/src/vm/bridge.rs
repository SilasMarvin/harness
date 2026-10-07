use std::task::Poll;

use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use anyhow::ensure;
use futures::FutureExt;
use futures::StreamExt;
use harness_core::Content;
use harness_core::Error;
use harness_core::programmatic_value;
use serde_json::Value;
use wasmtime::Caller;
use wasmtime::Extern;
use wasmtime::Linker;
use wasmtime::Memory;

use super::Completion;
use super::HostState;
use crate::output::BoundedBuffer;
use crate::output::ByteCounter;
use crate::output::bounded_message;

fn memory(caller: &mut Caller<'_, HostState>) -> Result<Memory> {
    caller
        .get_export("memory")
        .and_then(Extern::into_memory)
        .ok_or_else(|| anyhow!("guest memory missing"))
}
fn read(caller: &mut Caller<'_, HostState>, ptr: i32, len: i32, bound: usize) -> Result<String> {
    ensure!(ptr >= 0 && len >= 0 && len as usize <= bound, "invalid or oversized guest input");
    let mut bytes = vec![0u8; len as usize];
    memory(caller)?.read(&*caller, ptr as usize, &mut bytes)?;
    Ok(String::from_utf8(bytes)?)
}

pub(super) fn install(linker: &mut Linker<HostState>) -> Result<()> {
    linker.func_wrap_async(
        "harness",
        "tool_start",
        |mut caller: Caller<'_, HostState>,
         (name_ptr, name_len, input_ptr, input_len): (i32, i32, i32, i32)| {
            Box::new(async move {
                let result = async {
                    let name = read(&mut caller, name_ptr, name_len, 128)?;
                    let bound = caller.data().config.source_bytes;
                    let input_text = read(&mut caller, input_ptr, input_len, bound)?;
                    let state = caller.data_mut();
                    if !state.allowed.contains(&name) {
                        return Ok(-1);
                    }
                    if state.pending.len() + state.ready.len() >= state.config.max_pending {
                        return Ok(-2);
                    }
                    if state.calls >= state.config.max_calls {
                        return Ok(-3);
                    }
                    let argument_bytes = input_text.len() + name.len();
                    if argument_bytes
                        > state
                            .config
                            .pending_bytes
                            .saturating_sub(state.argument_bytes + state.ready_bytes)
                    {
                        return Ok(-4);
                    }
                    let Ok(input) = serde_json::from_str::<Value>(&input_text) else {
                        return Ok(-5);
                    };
                    state.calls += 1;
                    let id = state.calls;
                    state.argument_bytes += argument_bytes;
                    let cx = state.cx.clone();
                    state.pending.push(
                        async move {
                            let result = cx.invoke_tool(&name, input).await;
                            Completion { id, argument_bytes, result }
                        }
                        .boxed(),
                    );
                    // Poll owned invocations once so admission starts middleware immediately.
                    futures::future::poll_fn(|task| {
                        Poll::Ready(poll_completed(caller.data_mut(), task))
                    })
                    .await?;
                    Ok(id as i32)
                }
                .await;
                result.map_err(|error| host_error(&caller, error))
            })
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
                            && out_cap as usize == caller.data().config.bridge_bytes,
                        "invalid completion buffer"
                    );
                    if caller.data().ready.is_empty() {
                        let deadline = caller.data().deadline;
                        let completion = tokio::time::timeout_at(
                            tokio::time::Instant::from_std(deadline),
                            caller.data_mut().pending.next(),
                        )
                        .await
                        .map_err(|_| anyhow!("host tool deadline"))?
                        .ok_or_else(|| anyhow!("no pending native call"))?;
                        enqueue(caller.data_mut(), completion)?;
                    }
                    let state = caller.data_mut();
                    let encoded =
                        state.ready.pop_front().ok_or_else(|| anyhow!("completion missing"))?;
                    state.ready_bytes -= encoded.len();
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

fn host_error(caller: &Caller<'_, HostState>, error: anyhow::Error) -> wasmtime::Error {
    let diagnostic =
        bounded_message(format_args!("{error:#}"), caller.data().config.diagnostic_bytes)
            .unwrap_or_else(|_| "host bridge error exceeds diagnostic bound".into());
    wasmtime::Error::msg(diagnostic)
}

fn poll_completed(state: &mut HostState, task: &mut std::task::Context<'_>) -> Result<()> {
    loop {
        match state.pending.poll_next_unpin(task) {
            Poll::Ready(Some(completion)) => enqueue(state, completion)?,
            Poll::Pending | Poll::Ready(None) => return Ok(()),
        }
    }
}

fn enqueue(state: &mut HostState, completion: Completion) -> Result<()> {
    let Completion { id, argument_bytes, result } = completion;
    state.argument_bytes -= argument_bytes;
    if let Err(error @ (Error::Cancelled | Error::ShutDown | Error::Journal(_))) = result {
        state.fatal = Some(error);
        bail!("fatal native call");
    }
    let cap = state
        .config
        .bridge_bytes
        .min(state.config.pending_bytes.saturating_sub(state.argument_bytes + state.ready_bytes));
    let encoded = match encode(id, result, cap, state.config.diagnostic_bytes) {
        Ok(bytes) => bytes,
        Err(error) => {
            if matches!(
                error.downcast_ref::<Error>(),
                Some(Error::Cancelled | Error::ShutDown | Error::Journal(_))
            ) {
                state.fatal = error.downcast::<Error>().ok();
                bail!("fatal native projection");
            }
            let message = bounded_message(format_args!("{error:#}"), state.config.diagnostic_bytes)
                .unwrap_or_else(|_| "native result exceeds completion bound".into());
            encode(id, Err(Error::Tool(message)), cap, state.config.diagnostic_bytes)?
        }
    };
    state.ready_bytes += encoded.len();
    state.ready.push_back(encoded);
    Ok(())
}

fn encode(
    id: u32,
    result: harness_core::Result<Content>,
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
    }
    let mut encoded = BoundedBuffer { bytes: Vec::new(), cap };
    match result {
        Ok(content) => {
            let mut counter = ByteCounter { remaining: cap, written: 0 };
            serde_json::to_writer(&mut counter, &content)
                .map_err(|_| anyhow!("native content exceeds completion bound"))?;
            let envelope = Success { id, ok: true, value: programmatic_value(&content)? };
            serde_json::to_writer(&mut encoded, &envelope)?;
        }
        Err(error) => {
            let message = bounded_message(format_args!("{error}"), cap.min(diagnostics))?;
            serde_json::to_writer(&mut encoded, &Failure { id, ok: false, error: &message })?;
        }
    }
    Ok(encoded.bytes)
}
