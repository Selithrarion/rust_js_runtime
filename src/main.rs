use std::cell::RefCell;
use std::collections::HashMap;
use std::env;
use std::fs;
use std::panic;
use std::rc::Rc;
use tokio::sync::mpsc;
use url::Url;
use v8;

mod ops;
mod permissions;
mod state;
mod helpers;
mod modules;

use state::{JsRuntimeState};

// TODO: add debugger?
// TODO: workers?
// TODO: node resuliution + package json ?
// TODO: module graph + async load

type OpId = u32;
type ModuleId = i32;

#[derive(Debug)]
struct JsPanic(String);

fn run_loop(isolate: &mut v8::Isolate, state_rc: Rc<RefCell<JsRuntimeState>>) {
    loop {
        isolate.perform_microtask_checkpoint();

        let mut updates = Vec::new();
        {
            let mut state = state_rc.borrow_mut();
            if state.pending_ops.is_empty() {
                println!("[RUN_LOOP] No pending ops, exiting");
                break;
            }
            loop {
                match state.rx.try_recv() {
                    Ok(msg) => updates.push(msg),
                    Err(mpsc::error::TryRecvError::Empty) => break,
                    Err(_) => return,
                }
            }
        }

        if updates.is_empty() {
            std::thread::sleep(std::time::Duration::from_millis(1));
            continue;
        }

        v8::scope!(let scope, isolate);
        let context_global = match state_rc.borrow().context.as_ref() {
            Some(ctx) => ctx.clone(),
            None => continue,
        };
        let context = v8::Local::new(scope, context_global);
        let context_scope = &mut v8::ContextScope::new(scope, context);

        for msg in updates {
            match msg {
                state::AsyncOpResult::Delay { id } => {
                    let resolver_global = {
                        let mut state = state_rc.borrow_mut();
                        state.pending_ops.remove(&id)
                    };

                    if let Some(g) = resolver_global {
                        let resolver = v8::Local::new(context_scope, g);
                        let value = v8::undefined(context_scope).into();
                        let _ = resolver.resolve(context_scope, value);
                    }
                }
                state::AsyncOpResult::Fetch { id, text } => {
                    let resolver_global = {
                        let mut state = state_rc.borrow_mut();
                        state.pending_ops.remove(&id)
                    };
                    if let Some(g) = resolver_global {
                        let resolver = v8::Local::new(context_scope, g);
                        let value = v8::String::new(context_scope, &text)
                            .expect("Failed to create string for fetch result");
                        let _ = resolver.resolve(context_scope, value.into());
                    }
                }
                state::AsyncOpResult::ModuleLoad { id, path, source } => {
                    println!("[RUN_LOOP] Received ModuleLoad for: {}", path);
                    let resolver_global = {
                        let mut state = state_rc.borrow_mut();
                        state.pending_ops.remove(&id)
                    };
                    if let Some(g) = resolver_global {
                        let resolver = v8::Local::new(context_scope, g);
                        match modules::compile_and_run_module(
                            context_scope,
                            state_rc.clone(),
                            &path,
                            &source,
                        ) {
                            Some(module_global) => {
                                let module = v8::Local::new(context_scope, module_global);
                                let namespace = module.get_module_namespace();
                                let _ = resolver.resolve(context_scope, namespace);
                            }
                            None => {
                                let _ = resolver
                                    .reject(context_scope, v8::undefined(context_scope).into());
                            }
                        }
                    }
                }
            }
        }
    }
}

fn init_v8() -> v8::SharedRef<v8::Platform> {
    let platform = v8::new_default_platform(0, false).make_shared();
    v8::V8::initialize_platform(platform.clone());
    v8::V8::initialize();
    platform
}

fn shutdown_v8() {
    unsafe {
        v8::V8::dispose();
    }
    v8::V8::dispose_platform();
}

// TODO: PinScope errors T_T
// fn setup_global_template<'s>(
//     scope: &mut v8::PinScope<'s, '_>,
//     global_tmpl: &v8::Local<v8::ObjectTemplate>,
// ) {
//     fn set_function<'s>(
//         scope: &mut v8::PinScope<'s, '_>,
//         tmpl: &v8::Local<v8::ObjectTemplate>,
//         name: &str,
//         callback: impl v8::MapFnTo<v8::FunctionCallback>,
//     ) {
//         let name = v8::String::new(scope, name).unwrap();
//         let func_tmpl = v8::FunctionTemplate::new(scope, callback);
//         tmpl.set(name.into(), func_tmpl.into());
//     }
//
//     set_function(scope, global_tmpl, "print", rust_print);
//     set_function(scope, global_tmpl, "rust_panic", rust_panic);
//     set_function(scope, global_tmpl, "fetch", op_fetch);
//     set_function(scope, global_tmpl, "delay", op_delay);
//
//     let fs_obj_template = v8::ObjectTemplate::new(scope);
//     set_function(scope, &fs_obj_template, "readFile", op_fs_read_file);
//     global_tmpl.set(v8::String::new(scope, "fs").unwrap().into(), fs_obj_template.into());
// }

fn uptime_getter<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    _name: v8::Local<v8::Name>,
    _args: v8::PropertyCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let state_rc = helpers::get_runtime_state(scope);
    let state = state_rc.borrow();
    let uptime_secs = state.start_time.elapsed().as_secs_f64();
    rv.set(v8::Number::new(scope, uptime_secs).into());
}

fn main() {
    let orig_hook = panic::take_hook();
    panic::set_hook(Box::new(move |panic_info| {
        if let Some(js_panic) = panic_info.payload().downcast_ref::<JsPanic>() {
            eprintln!("[JS RUNTIME ERROR]: Uncaught Panic: '{}'", js_panic.0);
            if let Some(location) = panic_info.location() {
                eprintln!("at: {}:{}", location.file(), location.line());
            }
        } else {
            orig_hook(panic_info);
        }
    }));

    let args: Vec<String> = env::args().skip(1).collect();
    let mut permissions = permissions::Permissions::default();
    for arg in &args {
        if arg == "--allow-read" {
            permissions.allow_read = true;
        }
        if arg == "--allow-net" {
            permissions.allow_net = true;
        }
        // if arg == "--create-snapshot" {
        //     println!("[SNAPSHOT] Creating snapshot");
        //     create_snapshot();
        //     println!("[SNAPSHOT] Snapshot created at 'snapshot.bin'");
        //     return;
        // }
    }

    let filename = args
        .iter()
        .find(|arg| !arg.starts_with("--"))
        .map(String::from)
        .unwrap_or_else(|| "./code.js".to_string());

    println!("[RUNTIME]: Executing '{}'", filename);
    println!("[RUNTIME]: Permissions: {:?}", permissions);

    let start_time = std::time::Instant::now();

    let _platform = init_v8();

    let tokio_runtime = match tokio::runtime::Runtime::new() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("[RUNTIME ERROR]: Failed to initialize Tokio runtime: {}", e);
            return;
        }
    };

    {
        // let snapshot_path = PathBuf::from("./snapshot.bin");
        // let has_snapshot = snapshot_path.exists();
        // let create_params = if has_snapshot {
        //     println!("[RUNTIME] Found snapshot, loading from './snapshot.bin'");
        //     let snapshot_data = fs::read(snapshot_path).unwrap().into_boxed_slice();
        //     v8::CreateParams::default().snapshot_blob(snapshot_data.into_vec().into())
        // } else {
        //     println!("[RUNTIME] No snapshot found, starting from scratch");
        //     v8::CreateParams::default()
        // };
        // let isolate = &mut v8::Isolate::new(create_params);
        let isolate = &mut v8::Isolate::new(Default::default());

        isolate.set_microtasks_policy(v8::MicrotasksPolicy::Explicit);
        isolate.set_capture_stack_trace_for_uncaught_exceptions(true, 10);
        isolate
            .set_host_import_module_dynamically_callback(modules::host_import_module_dynamically_callback);
        isolate.set_host_initialize_import_meta_object_callback(
            modules::host_initialize_import_meta_object_callback,
        );

        let (tx, rx) = mpsc::unbounded_channel();
        let state = Rc::new(RefCell::new(JsRuntimeState {
            tx,
            rx,
            pending_ops: HashMap::new(),
            next_op_id: 0,
            rt_handle: tokio_runtime.handle().clone(),
            module_map: HashMap::new(),
            path_to_id_map: HashMap::new(),
            id_to_path_map: HashMap::new(),
            context: None,
            builtin_modules: {
                let mut modules = HashMap::new();
                modules.insert(
                    "node:runtime".to_string(),
                    &*Box::leak(
                        format!(
                            "export const versions = {{ v8: '{}' }};",
                            v8::V8::get_version()
                        )
                        .into_boxed_str(),
                    ),
                );
                modules
            },
            permissions,
            start_time,
            active_file_handles: HashMap::new(),
            file_state_key: None,
        }));
        isolate.set_slot(state.clone());

        {
            v8::scope!(let scope, isolate);

            let global_tmpl = v8::ObjectTemplate::new(scope);

            // if has_snapshot {
            //     let context = v8::Context::new(scope, Default::default());
            //     state.borrow_mut().context = Some(v8::Global::new(scope, context));
            // } else {
            let key = v8::Private::new(
                scope,
                Some(
                    v8::String::new(scope, "internal_state")
                        .expect("Failed to create private key string for internal state"),
                ),
            );
            let key_global = v8::Global::new(scope, key);
            state.borrow_mut().file_state_key = Some(key_global);

            let print_tmpl = v8::FunctionTemplate::new(scope, ops::op_print);
            let print_name =
                v8::String::new(scope, "print").expect("Failed to create 'print' string");
            global_tmpl.set(print_name.into(), print_tmpl.into());

            let panic_tmpl = v8::FunctionTemplate::new(scope, ops::op_panic);
            let panic_name =
                v8::String::new(scope, "rust_panic").expect("Failed to create 'rust_panic' string");
            global_tmpl.set(panic_name.into(), panic_tmpl.into());

            let fs_obj_template = v8::ObjectTemplate::new(scope);
            let read_file_tmpl = v8::FunctionTemplate::new(scope, ops::op_fs_read_file);
            let read_file_name =
                v8::String::new(scope, "readFile").expect("Failed to create 'readFile' string");
            let open_file_tmpl = v8::FunctionTemplate::new(scope, ops::op_fs_open);
            let open_file_name =
                v8::String::new(scope, "open").expect("Failed to create 'open' string");
            let read_tmpl = v8::FunctionTemplate::new(scope, ops::op_file_read);
            let read_name = v8::String::new(scope, "read").expect("Failed to create 'read' string");
            let close_tmpl = v8::FunctionTemplate::new(scope, ops::op_file_close);
            let close_name =
                v8::String::new(scope, "close").expect("Failed to create 'close' string");
            fs_obj_template.set(open_file_name.into(), open_file_tmpl.into());
            fs_obj_template.set(read_name.into(), read_tmpl.into());
            fs_obj_template.set(close_name.into(), close_tmpl.into());
            fs_obj_template.set(read_file_name.into(), read_file_tmpl.into());
            let fs_name = v8::String::new(scope, "fs").expect("Failed to create 'fs' string");
            global_tmpl.set(fs_name.into(), fs_obj_template.into());

            let fetch_tmpl = v8::FunctionTemplate::new(scope, ops::op_fetch);
            let fetch_name =
                v8::String::new(scope, "fetch").expect("Failed to create 'fetch' string");
            global_tmpl.set(fetch_name.into(), fetch_tmpl.into());

            let delay_tmpl = v8::FunctionTemplate::new(scope, ops::op_delay);
            let delay_name =
                v8::String::new(scope, "delay").expect("Failed to create 'delay' string");
            global_tmpl.set(delay_name.into(), delay_tmpl.into());

            let runtime_obj_template = v8::ObjectTemplate::new(scope);
            let uptime_name =
                v8::String::new(scope, "uptime").expect("Failed to create 'uptime' string");
            let runtime_name = v8::String::new(scope, "runtime")
                .expect("Failed to create 'runtime' string")
                .into();
            runtime_obj_template.set_accessor(uptime_name.into(), uptime_getter);
            let read_bytes_tmpl = v8::FunctionTemplate::new(scope, ops::op_read_file_bytes);
            let read_bytes_name = v8::String::new(scope, "readFileAsBytes")
                .expect("Failed to create 'readFileAsBytes' string");
            runtime_obj_template.set(read_bytes_name.into(), read_bytes_tmpl.into());
            global_tmpl.set(runtime_name, runtime_obj_template.into());

            let context = v8::Context::new(
                scope,
                v8::ContextOptions {
                    global_template: Some(global_tmpl),
                    ..Default::default()
                },
            );
            let context_global = v8::Global::new(scope, context);
            state.borrow_mut().context = Some(context_global);
            // }

            if !state.borrow().permissions.allow_read {
                eprintln!(
                    "[RUNTIME ERROR]: Permission denied: cannot read entry point '{}'. Requires --allow-read.",
                    filename
                );
                return;
            }

            let context = state.borrow().context.as_ref().unwrap().clone();
            let context = v8::Local::new(scope, context);
            let context_scope = &mut v8::ContextScope::new(scope, context);
            let source_code = match fs::read_to_string(&filename) {
                Ok(code) => code,
                Err(e) => {
                    eprintln!(
                        "[RUNTIME ERROR]: Failed to read entry point '{}': {}",
                        filename, e
                    );
                    return;
                }
            };
            let path = std::fs::canonicalize(&filename)
                .and_then(|p| {
                    Url::from_file_path(p).map_err(|_| {
                        std::io::Error::new(std::io::ErrorKind::Other, "URL conversion failed")
                    })
                })
                .map(|url| url.to_string())
                .expect("Failed to create canonical path for entry module");

            let _ = modules::compile_and_run_module(context_scope, state.clone(), &path, &source_code);
        }

        run_loop(isolate, state);
    }

    shutdown_v8();
}

// // TODO: borrow checker
// fn create_snapshot() {
//     let mut creator = v8::snapshot::SnapshotCreator::new(None);
//     let isolate = unsafe { creator.get_isolate() };

//     let blob = {
//         v8::scope!(scope, isolate);
//         let global_tmpl = v8::ObjectTemplate::new(scope);

//         let key = v8::Private::new(
//             scope,
//             Some(v8::String::new(scope, "internal_state").unwrap()),
//         );

//         let print_tmpl = v8::FunctionTemplate::new(scope, rust_print);
//         let print_name = v8::String::new(scope, "print").unwrap();
//         global_tmpl.set(print_name.into(), print_tmpl.into());

//         let panic_tmpl = v8::FunctionTemplate::new(scope, rust_panic);
//         let panic_name = v8::String::new(scope, "rust_panic").unwrap();
//         global_tmpl.set(panic_name.into(), panic_tmpl.into());

//         let fs_obj_template = v8::ObjectTemplate::new(scope);
//         let read_file_tmpl = v8::FunctionTemplate::new(scope, op_fs_read_file);
//         let read_file_name = v8::String::new(scope, "readFile").unwrap();
//         let open_file_tmpl = v8::FunctionTemplate::new(scope, op_fs_open);
//         let open_file_name = v8::String::new(scope, "open").unwrap();
//         let read_tmpl = v8::FunctionTemplate::new(scope, op_file_read);
//         let read_name = v8::String::new(scope, "read").unwrap();
//         let close_tmpl = v8::FunctionTemplate::new(scope, op_file_close);
//         let close_name = v8::String::new(scope, "close").unwrap();
//         fs_obj_template.set(open_file_name.into(), open_file_tmpl.into());
//         fs_obj_template.set(read_name.into(), read_tmpl.into());
//         fs_obj_template.set(close_name.into(), close_tmpl.into());
//         fs_obj_template.set(read_file_name.into(), read_file_tmpl.into());
//         let fs_name = v8::String::new(scope, "fs").unwrap();
//         global_tmpl.set(fs_name.into(), fs_obj_template.into());

//         let fetch_tmpl = v8::FunctionTemplate::new(scope, op_fetch);
//         let fetch_name = v8::String::new(scope, "fetch").unwrap();
//         global_tmpl.set(fetch_name.into(), fetch_tmpl.into());

//         let delay_tmpl = v8::FunctionTemplate::new(scope, op_delay);
//         let delay_name = v8::String::new(scope, "delay").unwrap();
//         global_tmpl.set(delay_name.into(), delay_tmpl.into());

//         let runtime_obj_template = v8::ObjectTemplate::new(scope);
//         let uptime_name = v8::String::new(scope, "uptime").unwrap();
//         let runtime_name = v8::String::new(scope, "runtime").unwrap().into();
//         runtime_obj_template.set_accessor(uptime_name.into(), uptime_getter);
//         let read_bytes_tmpl = v8::FunctionTemplate::new(scope, op_read_file_bytes);
//         let read_bytes_name = v8::String::new(scope, "readFileAsBytes").unwrap();
//         runtime_obj_template.set(read_bytes_name.into(), read_bytes_tmpl.into());
//         global_tmpl.set(runtime_name, runtime_obj_template.into());

//         let context = v8::Context::new(
//             scope,
//             v8::ContextOptions {
//                 global_template: Some(global_tmpl),
//                 ..Default::default()
//             },
//         );

//         creator.set_default_context(context);
//         creator.add_data(context, key);

//         creator.create_blob(v8::snapshot::FunctionCodeHandling::Keep)
//     };

//     if let Some(blob) = blob {
//         fs::write("./snapshot.bin", &*blob).unwrap();
//     }
// }
