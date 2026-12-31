(() => {
    'use strict';
    const freeze = Object.freeze;
    const define = Object.defineProperty;
    const descriptor = Object.getOwnPropertyDescriptor;
    const prototype = Object.getPrototypeOf;
    const keys = Reflect.ownKeys;
    const isArray = Array.isArray;
    const objectPrototype = Object.prototype;
    const arrayPrototype = Array.prototype;
    const stringify = JSON.stringify;
    const parse = JSON.parse;
    const maxChars = 2 * 1024 * 1024;
    const input = deepFreeze(parse(__INPUT_JSON_LITERAL__));
    const original = stringify(input);

    function deepFreeze(value) {
        if (value !== null && typeof value === 'object') {
            for (const key of keys(value)) deepFreeze(descriptor(value, key).value);
            freeze(value);
        }
        return value;
    }

    // Remove every standard route to a string-compiling constructor. Do not
    // install host modules or host callbacks in this QuickJS context.
    for (const functionPrototype of [
        Function.prototype,
        prototype(function* () {}),
        prototype(async function () {}),
        prototype(async function* () {}),
    ]) {
        define(functionPrototype, 'constructor', {
            value: undefined, configurable: false, writable: false
        });
        freeze(functionPrototype);
    }
    for (const name of [
        'Object', 'Array', 'JSON', 'Reflect', 'String', 'Number',
        'Boolean', 'Math', 'Set', 'Map', 'RegExp', 'Date', 'BigInt',
        'Symbol', 'Error', 'TypeError', 'RangeError', 'SyntaxError', 'ReferenceError',
    ]) {
        const value = globalThis[name];
        if (value.prototype) freeze(value.prototype);
        define(globalThis, name, {
            value: freeze(value), writable: false, configurable: false
        });
    }
    for (const name of [
        'require', 'process', 'module', 'exports', 'Buffer', 'console', 'std', 'os',
        'fetch', 'WebSocket', 'XMLHttpRequest', 'navigator', 'performance', 'Intl',
        'queueMicrotask', 'setImmediate', 'setTimeout', 'setInterval',
        'clearImmediate', 'clearTimeout', 'clearInterval', 'Worker',
        'SharedArrayBuffer', 'Atomics', 'WebAssembly', 'eval', 'Function',
        'Promise', 'Proxy', 'FinalizationRegistry', 'WeakRef',
        'ArrayBuffer', 'DataView', 'Int8Array', 'Uint8Array',
        'Uint8ClampedArray', 'Int16Array', 'Uint16Array', 'Int32Array',
        'Uint32Array', 'Float16Array', 'Float32Array', 'Float64Array',
        'BigInt64Array', 'BigUint64Array',
    ]) {
        define(globalThis, name, {
            value: undefined, writable: false, configurable: false
        });
    }

    function stringArray(candidate, expectedLength) {
        if (!isArray(candidate) || prototype(candidate) !== arrayPrototype) return null;
        const length = descriptor(candidate, 'length').value;
        if (length > 100000 || (expectedLength !== null && length !== expectedLength)) {
            return null;
        }
        if (keys(candidate).length !== length + 1) return null;
        const clean = [];
        for (let i = 0; i < length; i++) {
            const field = descriptor(candidate, i);
            if (!field || field.enumerable !== true || typeof field.value !== 'string') return null;
            if (field.value.length > maxChars) return null;
            clean.push(field.value);
        }
        return clean;
    }

    function plainTable(candidate) {
        if (!candidate || prototype(candidate) !== objectPrototype) return null;
        if (keys(candidate).length !== 2) return null;
        const c = descriptor(candidate, 'columns');
        const r = descriptor(candidate, 'rows');
        if (!c || !r || c.enumerable !== true || r.enumerable !== true) return null;
        const columns = stringArray(c.value, null);
        if (!columns || !columns.length || columns.length > 1000) return null;
        if (columns.some(name => !name) || new Set(columns).size !== columns.length) return null;
        const list = r.value;
        if (!isArray(list) || prototype(list) !== arrayPrototype) return null;
        const length = descriptor(list, 'length').value;
        if (length > 100000 || keys(list).length !== length + 1) return null;
        const rows = [];
        let chars = columns.reduce((sum, cell) => sum + cell.length, 0);
        let cells = columns.length;
        for (let i = 0; i < length; i++) {
            const field = descriptor(list, i);
            if (!field || field.enumerable !== true) return null;
            const row = stringArray(field.value, columns.length);
            if (!row) return null;
            chars += row.reduce((sum, cell) => sum + cell.length, 0);
            cells += row.length;
            if (chars > maxChars || cells > 250000) return null;
            rows.push(row);
        }
        return { columns, rows };
    }

    const control = freeze({
        validate(fn) {
            if (typeof fn !== 'function') return 'missing';
            if (fn(input) !== true) return 'rejected';
            return stringify(input) === original ? 'passed' : 'input_changed';
        },
        transform(fn) {
            if (typeof fn !== 'function') return null;
            const output = plainTable(fn(input));
            if (!output || stringify(input) !== original) return null;
            const text = stringify(output);
            return text.length <= maxChars ? text : null;
        },
        verify(fn, outputText) {
            if (typeof fn !== 'function') return 'missing';
            const output = deepFreeze(parse(outputText));
            if (fn(input, output) !== true) return 'rejected';
            if (stringify(input) !== original || stringify(output) !== outputText) {
                return 'input_or_output_changed';
            }
            return 'passed';
        }
    });
    define(globalThis, '__lizi_control', {
        value: control, writable: false, configurable: false
    });
})();
