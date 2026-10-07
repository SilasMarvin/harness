(function (start, isPromise, contentBytes, namesJson, outputCap, maxBlocks, maxImages) {
    'use strict';
    const parse = JSON.parse;
    const stringify = JSON.stringify;
    const create = Object.create;
    const freeze = Object.freeze;
    const keys = Object.keys;
    const own = Function.call.bind(Object.prototype.hasOwnProperty);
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

    const describe = (error) => {
        try { return typeof error?.message === 'string' ? error.message : StringCtor(error); }
        catch { return 'The script threw a value that cannot be described'; }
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
                '-1': 'Undeclared native capability', '-2': 'Pending native call count exceeds bound',
                '-3': 'Native call count exceeds bound', '-4': 'Aggregate pending bytes exceed bound',
                '-5': 'Invalid native JSON arguments', '-6': 'Recursive code entry forbidden'
            };
            if (id <= 0) throw new ErrorCtor(errors[id] || 'Native call admission failed');
            set(id, { resolve, reject });
        } catch (error) { reject(error); }
    }));
    const tools = create(null);
    for (const name of parse(namesJson)) tools[name] = freeze((args) => callTool(name, args));
    freeze(tools);
    const items = [];
    let size = 2;
    let images = 0;
    const append = (item) => {
        const encoded = serialize(item);
        const nextSize = size + contentBytes(encoded) + (items.length === 0 ? 0 : 1);
        if (nextSize > outputCap || items.length >= maxBlocks) throw new ErrorCtor('Guest output exceeds bound');
        // Snapshot the validated JSON so getters and toJSON run only once.
        items.push(parse(encoded));
        size = nextSize;
    };
    const text = freeze((value) => {
        if (isPromise(value)) throw new ErrorCtor('Await Promise values before text()');
        const result = typeof value === 'string' ? value : serialize(value);
        if (result === undefined) throw new ErrorCtor('Undefined output');
        append({ type: 'text', text: result });
    });
    const image = freeze((result) => {
        if (!result || keys(result).length !== 3 || !['type', 'media_type', 'data'].every(k => own(result, k))) {
            throw new ErrorCtor('Image requires tagged base64 object');
        }
        const { type, media_type, data } = result;
        if (type !== 'image' || typeof media_type !== 'string' || typeof data !== 'string') {
            throw new ErrorCtor('Image requires tagged base64 object');
        }
        if (images >= maxImages) throw new ErrorCtor('Image count exceeds bound');
        append({ type: 'image', media_type, data });
        images++;
    });
    return freeze({
        run(fn) { return fn(tools, callTool, text, image); },
        settle(wire) {
            const response = parse(wire);
            const entry = get(response.id);
            if (!entry) throw new ErrorCtor('Unknown native completion id');
            remove(response.id);
            if (response.ok) entry.resolve(response.value);
            else entry.reject(new ErrorCtor(response.error));
        },
        pending() { return pending.size; },
        discarded_jobs() { text('Code mode: discarded queued Promise continuations after top-level settlement.'); },
        finish(value) {
            finished = true;
            if (value !== undefined) {
                if (typeof value === 'string') text(value);
                else append({ type: 'json', value });
            }
            return stringify(items);
        },
        describe
    });
})
