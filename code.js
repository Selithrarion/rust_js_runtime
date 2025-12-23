import { add } from './math.js';
import { versions } from 'node:runtime';

print("Start JS from code.js (as a module)");
print("V8 Version from built-in module:", versions.v8);

print("2 + 3 =", add(2, 3));

print("Runtime uptime:", runtime.uptime);
await delay(500);
print("Runtime uptime after 500ms:", runtime.uptime);

print("Testing dynamic import with a plain JavaScript module.");
try {
    const confettiModule = await import('https://cdn.jsdelivr.net/npm/canvas-confetti@1.9.3/+esm');
    print("Successfully imported canvas-confetti. Has a default export:", typeof confettiModule.default === 'function');
} catch (e) {
    print("Error during dynamic import:", e.message, e.stack);
}

print("Testing stateful file API");
try {
    const file = fs.open('./test.txt');
    if (file) {
        print("File opened successfully");
        const content = fs.read(file);
        print("Read from file:", content);
        fs.close(file);
        print("File closed explicitly");
    }
} catch (e) {
    print("Error:", e.message);
}

print("zero-copy read");
try {
    const bytes = runtime.readFileAsBytes('./Cargo.toml');
    print(`Successfully read ./Cargo.toml: ${bytes.length} bytes.`);
    print("First 10 bytes:", bytes.slice(0, 10));
} catch (e) {
    print("Error:", e.message);
}