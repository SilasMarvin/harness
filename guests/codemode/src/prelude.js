(function (start, emit, isPromise, namesJson) {
    'use strict';
    const parse = JSON.parse;
    const stringify = JSON.stringify;
    const create = Object.create;
    const freeze = Object.freeze;
    const own = Function.call.bind(Object.prototype.hasOwnProperty);
    const tag = Function.call.bind(Object.prototype.toString);
    const ErrorCtor = Error;
    const PromiseCtor = Promise;
    const StringCtor = String;
    const pending = new Map();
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

    // The error's type and message, and where it was thrown; line numbers match the program's.
    // Each property is read once, so a getter's side effects happen at most once.
    const describe = (error) => {
        try {
            const message = error?.message;
            if (typeof message !== 'string') return StringCtor(error);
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
    const callTool = freeze((name, args) => new PromiseCtor((resolve, reject) => {
        try {
            if (finished) throw new ErrorCtor('Execution already settled');
            if (typeof name !== 'string') throw new ErrorCtor('Tool name must be a string');
            const input = serialize(args);
            if (input === undefined) throw new ErrorCtor('Undefined native arguments');
            const id = start(name, input);
            const errors = {
                '-1': `unknown tool: ${name}`,
                '-2': 'too many tool calls are in flight; await some first',
                '-3': 'this program has made as many tool calls as it may',
                '-4': 'the arguments of the tool calls in flight are too large',
                '-5': 'the tool arguments are not valid JSON'
            };
            if (id <= 0) throw new ErrorCtor(errors[id] || 'the tool call could not start');
            set(id, { resolve, reject });
        } catch (error) { reject(error); }
    }));
    const tools = create(null);
    for (const name of parse(namesJson)) tools[name] = freeze((args) => callTool(name, args));
    freeze(tools);
    const emitErrors = {
        '-1': 'the output exceeds the output limit',
        '-2': 'the output has as many images as it may',
        '-3': 'image() takes a NativeImage, an image block {type: "image", data, mimeType}, a base64 data: URL, or {image_url} holding one, of PNG, JPEG, GIF or WebP data',
        '-4': 'the output is not valid JSON',
        '-5': 'the image exceeds the image size limit',
        '-6': 'the output has as many items as it may'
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
            const response = parse(wire);
            const entry = get(response.id);
            if (!entry) throw new ErrorCtor('Unknown native completion id');
            remove(response.id);
            if (response.ok) {
                entry.resolve(response.value);
            } else {
                // The failure's message, and its value when the bridge had room for it.
                const error = new ErrorCtor(response.error);
                if (response.value !== null) error.value = response.value;
                entry.reject(error);
            }
        },
        pending() { return pending.size; },
        finish(value) {
            finished = true;
            if (value !== undefined) output(2, stringify(render(value)));
        },
        exited() { return exited; },
        describe
    });
})
