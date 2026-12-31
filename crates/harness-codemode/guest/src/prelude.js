(function (start, resume, emit, isPromise, repair, toolsJson, limitsJson) {
    'use strict';
    const parse = JSON.parse;
    const rawJSON = JSON.rawJSON;
    const nativeStringify = JSON.stringify;
    const create = Object.create;
    const freeze = Object.freeze;
    const values = Object.values;
    const isArray = Array.isArray;
    const own = Function.call.bind(Object.prototype.hasOwnProperty);
    const tag = Function.call.bind(Object.prototype.toString);
    const includes = Function.call.bind(String.prototype.includes);
    const toWellFormed = Function.call.bind(String.prototype.toWellFormed);
    const isSafeInteger = Number.isSafeInteger;
    const captureStackTrace = Error.captureStackTrace;
    const ErrorCtor = Error;
    const PromiseCtor = Promise;
    const StringCtor = String;
    const BigIntCtor = BigInt;
    const limits = parse(limitsJson);
    // Calls started and not yet settled, by id.
    const pending = new Map();
    // Calls the host made wait for room, oldest first, with the arguments to start them with.
    const waiting = [];
    let finished = false;
    const get = pending.get.bind(pending);
    const set = pending.set.bind(pending);
    const remove = pending.delete.bind(pending);

    // Preserve ordinary instance overrides while making helper intrinsics immutable.
    for (const prototype of [Object.prototype, Function.prototype, Array.prototype,
        Promise.prototype, Map.prototype, String.prototype, Error.prototype]) {
        for (const key of ['constructor', 'name', 'message', 'toString', 'toLocaleString', 'valueOf', 'toJSON']) {
            const descriptor = Object.getOwnPropertyDescriptor(prototype, key);
            if (!descriptor || !descriptor.configurable || !own(descriptor, 'value')) continue;
            const value = descriptor.value;
            const accessor = {
                get field() { return value; },
                set field(next) {
                    if (this === prototype) throw new ErrorCtor('Cannot mutate a helper intrinsic');
                    Object.defineProperty(this, key, { value: next, writable: true, enumerable: true, configurable: true });
                }
            };
            Object.defineProperty(prototype, key, {
                ...Object.getOwnPropertyDescriptor(accessor, 'field'), enumerable: descriptor.enumerable
            });
        }
        freeze(prototype);
    }
    for (const name of ['JSON', 'Object', 'Function', 'Array', 'Promise', 'Map', 'String', 'Error']) {
        freeze(globalThis[name]);
        Object.defineProperty(globalThis, name, { value: globalThis[name], writable: false, configurable: false });
    }

    // A program cutting a string can leave half a surrogate pair, which only JavaScript strings
    // hold. In every text that leaves the program it is U+FFFD; JSON text has it as an escape.
    const stringify = (value, replacer) => {
        const json = nativeStringify(value, replacer);
        return json !== undefined && includes(json, '\\ud') ? repair(json) : json;
    };
    // An integer a number cannot hold is a BigInt in the program, and an integer in JSON. The
    // host reads integers of 64 bits.
    Object.defineProperty(BigInt.prototype, 'toJSON', {
        value: function toJSON() {
            if (this < -(2n ** 63n) || this >= 2n ** 64n) {
                throw new ErrorCtor(`${this} is not a 64-bit integer; make it a string with String()`);
            }
            return rawJSON(StringCtor(this));
        }, writable: true, configurable: true
    });
    const revive = (_key, value, { source }) =>
        typeof value !== 'number' || isSafeInteger(value) || includes(source, '.') || includes(source, 'e')
            ? value : BigIntCtor(source);

    // An error's type and message, and where it was thrown; line numbers match the program's.
    // Each of those properties is read once, so a getter's side effects happen at most once. A
    // thrown value without a message is described as `text()` would add it.
    const describe = (error) => toWellFormed(description(error));
    const description = (error) => {
        try {
            const message = error?.message;
            if (typeof message !== 'string') return render(error);
            const name = error.name;
            const stack = error.stack;
            const label = typeof name === 'string' ? name : 'Error';
            const trace = typeof stack === 'string' ? stack.trimEnd() : '';
            return trace ? `${label}: ${message}\n${trace}` : `${label}: ${message}`;
        } catch {
            try { return tag(error); } catch { return 'The program threw a value that cannot be described'; }
        }
    };
    const serialize = (value) => stringify(value, (_key, item) => {
        if (isPromise(item)) throw new ErrorCtor('Await Promise values before emitting or passing arguments');
        return item;
    });
    // How the program calls each tool, such as `tools.name`, by name.
    const expressions = create(null);
    // The call to the tool `name`, which the program made through `via`. Its Error is made
    // here, so its stack is the program's from that call; a refusal or failure rejects with it.
    const call = (name, args, via) => new PromiseCtor((resolve, reject) => {
        const error = new ErrorCtor();
        captureStackTrace(error, via);
        if (typeof name === 'string') error.tool = name;
        const refuse = (message) => {
            error.message = message;
            reject(error);
        };
        if (finished) return refuse('Execution already settled');
        if (typeof name !== 'string') return refuse('Tool name must be a string');
        let input;
        try {
            input = serialize(args === undefined ? {} : args);
        } catch (thrown) {
            return reject(thrown);
        }
        if (input === undefined) return refuse('Undefined native arguments');
        const id = start(toWellFormed(name), input);
        const refusals = {
            '-1': `unknown tool: ${name}`,
            '-3': `this program has made as many tool calls as it may (${limits.max_calls})`,
            '-4': `the tool call's arguments exceed the limit of ${limits.pending_bytes} bytes`,
            '-5': 'the tool arguments are not valid JSON'
        };
        if (id < 0) return refuse(refusals[id] || 'the tool call could not start');
        const entry = { expression: expressions[name], error, resolve, reject };
        if (id === 0) waiting.push({ input, entry });
        else set(id, entry);
    });
    const callTool = freeze(function callTool(name, args) { return call(name, args, callTool); });
    const tools = create(null);
    for (const [name, expression] of parse(toolsJson)) {
        expressions[name] = expression;
        const tool = (args) => call(name, args, tool);
        tools[name] = freeze(tool);
    }
    freeze(tools);
    const emitErrors = {
        '-1': `the output exceeds the output limit of ${limits.output_bytes} bytes`,
        '-2': `the output has as many images as it may (${limits.max_images})`,
        '-3': 'image() takes a NativeImage, an image block {type: "image", data, mimeType}, a base64 data: URL, or {image_url} holding one, of PNG, JPEG, GIF or WebP data',
        '-4': 'the output is not valid JSON',
        '-5': `the image exceeds the image size limit of ${limits.image_decoded_bytes} bytes`,
        '-6': `the output has as many items as it may (${limits.max_blocks})`
    };
    // Thrown by exit() to unwind the program, which has already ended.
    const EXIT = freeze(create(null));
    let exited = false;
    // Kinds: text (0), an image (1), the return value (2), a console line (4); each as JSON.
    const output = (kind, encoded) => {
        if (exited) throw EXIT;
        const code = emit(kind, encoded);
        if (code < 0) throw new ErrorCtor(emitErrors[code] || 'the output could not be added');
    };
    // Strings as they are, other primitives as their string form, everything else as JSON.
    const render = (value) => {
        if (typeof value === 'string') return value;
        if (isPromise(value)) throw new ErrorCtor('Await Promise values before adding them to the output');
        if (value === null || (typeof value !== 'object' && typeof value !== 'function')) return StringCtor(value);
        const json = serialize(value);
        return json === undefined ? StringCtor(value) : json;
    };
    // Whether a parsed JSON value is a NativeImage, as a tool returns one.
    const isImage = (value) => value !== null && typeof value === 'object' && !isArray(value)
        && value.type === 'image' && typeof value.media_type === 'string' && typeof value.data === 'string';
    // Whether a parsed JSON value holds a NativeImage anywhere below its top level.
    const holdsImage = (root) => {
        const unseen = [root];
        while (unseen.length > 0) {
            const items = values(unseen.pop());
            for (let i = 0; i < items.length; i++) {
                const item = items[i];
                if (item === null || typeof item !== 'object') continue;
                if (isImage(item)) return true;
                unseen.push(item);
            }
        }
        return false;
    };
    const format = (value) => {
        try {
            if (value instanceof ErrorCtor) return `${value.name}: ${value.message}`;
            return render(value);
        } catch {
            try { return StringCtor(value); } catch { return '[a value that cannot be printed]'; }
        }
    };
    const text = freeze((value) => output(0, stringify(render(value))));
    const image = freeze((value) => {
        const encoded = serialize(value);
        if (encoded === undefined) throw new ErrorCtor(emitErrors['-3']);
        output(1, encoded);
    });
    const log = (...values) => output(4, stringify(values.map(format).join(' ')));
    const console = freeze({ log, info: log, warn: log, error: log, debug: log });
    const exit = freeze(() => {
        exited = true;
        finished = true;
        throw EXIT;
    });
    return freeze({
        run(fn) { return fn(tools, callTool, text, image, console, exit); },
        settle(wire) {
            let response = parse(wire);
            if (response.big) response = parse(wire, revive);
            const entry = get(response.id);
            if (!entry) throw new ErrorCtor('Unknown native completion id');
            remove(response.id);
            // The finished call made room, so start the waiting calls the host now has room for.
            while (waiting.length > 0) {
                const id = resume(waiting[0].input);
                if (id === 0) break;
                set(id, waiting.shift().entry);
            }
            if (response.ok) {
                entry.resolve(response.value);
            } else {
                // The failure's message, and its value when the bridge had room for it.
                const error = entry.error;
                error.message = `${entry.expression} failed: ${response.error}`;
                if (response.value !== null) error.value = response.value;
                entry.reject(error);
            }
        },
        pending() { return pending.size + waiting.length; },
        // A returned NativeImage is added as an image. One inside another value is refused, as
        // it would be added as base64 text.
        finish(value) {
            finished = true;
            if (value === undefined) return;
            if (value === null || typeof value !== 'object' || isPromise(value)) {
                return output(2, stringify(render(value)));
            }
            const json = serialize(value);
            if (json === undefined) return output(2, stringify(StringCtor(value)));
            const snapshot = parse(json);
            if (isImage(snapshot)) return output(1, json);
            if (holdsImage(snapshot)) {
                throw new ErrorCtor('the return value holds a NativeImage, which would be added as base64 text; add images to the output with image()');
            }
            output(2, stringify(json));
        },
        exited() { return exited; },
        describe
    });
})
