use rquickjs::Context;
use rquickjs::Function;
use rquickjs::Runtime;

#[link(wasm_import_module = "harness")]
unsafe extern "C" {
    fn tool_call(
        name: *const u8,
        name_len: usize,
        input: *const u8,
        input_len: usize,
        output: *mut u8,
        capacity: usize,
    ) -> i32;
}

#[unsafe(no_mangle)]
pub extern "C" fn allocate(len: usize) -> *mut u8 {
    Box::into_raw(vec![0u8; len].into_boxed_slice()) as *mut u8
}

/// # Safety
/// `ptr` must be an unreleased buffer returned by allocate/run, with its exact length.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn release(ptr: *mut u8, len: usize) {
    drop(unsafe { Box::from_raw(std::ptr::slice_from_raw_parts_mut(ptr, len)) });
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
    context.with(|cx| {
        let bridge_bytes = payload["bridge_bytes"].as_u64().ok_or("missing bridge limit")? as usize;
        let call = Function::new(cx.clone(), move |name: String, input: String| -> String {
            let mut output = vec![0u8; bridge_bytes];
            let len = unsafe { tool_call(name.as_ptr(), name.len(), input.as_ptr(), input.len(),
                output.as_mut_ptr(), output.len()) };
            if len < 0 { return r#"{"ok":false,"error":"host response exceeds bound"}"#.into(); }
            String::from_utf8_lossy(&output[..len as usize]).into_owned()
        }).map_err(|e| e.to_string())?;
        cx.globals().set("__call", call).map_err(|e| e.to_string())?;
        let source = payload["source"].as_str().ok_or("missing source")?;
        let names = &payload["names"];
        let max_blocks = payload["max_blocks"].as_u64().ok_or("missing block limit")?;
        let max_images = payload["max_images"].as_u64().ok_or("missing image limit")?;
        let program = format!(r#"
            const __native = __call;
            delete globalThis.__call;
            const callTool = (name,args) => {{
                const r=JSON.parse(__native(name,JSON.stringify(args)));
                if(!r.ok) throw Error(r.error);
                return r.value;
            }};
            const tools=Object.create(null);
            for(const name of {names}) tools[name]=(args)=>callTool(name,args);
            Object.freeze(tools);
            const __items=[];
            let __images=0;
            let __size=0;
            const text=(v)=>{{
                const s=typeof v==='string'?v:JSON.stringify(v);
                if(s===undefined) throw Error('undefined output');
                __size+=s.length;
                if(__size>{output_cap} || __items.length>={max_blocks}) throw Error('guest output exceeds bound');
                __items.push({{type:'text',text:s}});
            }};
            const image=(r)=>{{
                if(!r || Object.keys(r).length!==3 || !['type','media_type','data'].every(k=>Object.prototype.hasOwnProperty.call(r,k)) || r.type!=='image' || typeof r.media_type!=='string' || typeof r.data!=='string') throw Error('image requires tagged base64 object');
                if(__images>={max_images}) throw Error('image count exceeds bound');
                __images++;
                __items.push({{type:'image',media_type:r.media_type,data:r.data}});
            }};
            const __value=(function(){{ {source}
 }})();
            if(__value && typeof __value.then==='function') throw Error('Promise results are unsupported by this synchronous spike');
            if(__value!==undefined) {{ if(typeof __value==='string') text(__value); else __items.push({{type:'json',value:__value}}); }}
            JSON.stringify({{items:__items}})
        "#);
        match cx.eval::<String, _>(program) {
            Ok(value) => Ok(value),
            Err(error) => {
                let exception = cx.catch();
                let text = exception.as_object().and_then(|o| o.get::<_, String>("message").ok());
                Err(text.unwrap_or_else(|| error.to_string()))
            }
        }
    })
}

/// # Safety
/// `ptr..ptr+len` must contain a live source buffer allocated in this guest memory.
#[unsafe(no_mangle)]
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
                if error.len() <= cap {
                    serde_json::json!({"ok":false,"error":error})
                } else {
                    serde_json::json!({"ok":false,"error":"guest diagnostic exceeds bound"})
                }
            }
        },
        Err(error) => serde_json::json!({"ok":false,"error":error.to_string()}),
    };
    let encoded = outcome.to_string().into_bytes().into_boxed_slice();
    let len = encoded.len();
    let ptr = Box::into_raw(encoded) as *mut u8 as u32;
    ((ptr as u64) << 32) | len as u64
}
