## rust js runtime

a javascript runtime research built on top of v8 and tokio

so using v8 + tokio + rust glue code. like deno  
nodejs is v8 + libuv  + c++ glue code

cargo run -- --allow-read --allow-net ./code.js

---

### how it works

*   v8 is pinned to the main thread
*   i/o, timers (macrotasks) are offloaded to tokio worker threads
*   communication between v8 and tokio is done via an mpsc channel. v8 sends an op, rust does its thing on a worker, sends the result back
*   the main thread spins a `run_loop`, checking for results from tokio and feeding them back to v8 promises
*   op_fs done with arc leaking to allow both explicit op_file_close and gc finalizer hook (v8::Weak)

### what it can do

*   es modules (static & dynamic `import`)
*   async ops via promises (`fetch`, `delay`, `fs.readFile`).
*   deno-style permissions (`--allow-net`, `--allow-read`)
*   zero-copy file reading (`readFileAsBytes`)
*   stateful file api (`fs.open`, `fs.read`, `fs.close`) with proper gc handling


### what's next / todo

*   typescript support?
*   module graph + async module resolution
*   workers. couldn't finish snapshots cuz of rust borrow checker
