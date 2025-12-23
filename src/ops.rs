use std::fs;
use std::io::Read;
use std::sync::{Arc, Mutex};
use v8;

use super::helpers::get_runtime_state;
use super::helpers;
use super::permissions;
use super::state::{AsyncOpResult, FileState};
use super::JsPanic;

pub fn op_print<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: v8::FunctionCallbackArguments,
    mut _retval: v8::ReturnValue,
) {
    let len = args.length();
    let mut out = String::with_capacity((len * 10) as usize); // preallocate
    for i in 0..len {
        let val = args.get(i);
        let val_str = val.to_string(scope).unwrap_or(v8::String::empty(scope));
        let rust_str = val_str.to_rust_string_lossy(scope);
        if i > 0 {
            out.push(' ');
        }
        out.push_str(&rust_str);
    }
    println!("[JS]: {}", out);
}
pub fn op_panic<'s>(
    _scope: &mut v8::PinScope<'s, '_>,
    _args: v8::FunctionCallbackArguments,
    mut _retval: v8::ReturnValue,
) {
    std::panic::panic_any(JsPanic("Oops! Explicit panic from JS.".to_string()));
}
pub fn op_delay<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue,
) {
    let state_rc = get_runtime_state(scope);
    let (op_id, tx, rt_handle, promise) = helpers::prepare_async_op(scope, &state_rc);
    retval.set(promise.into());

    let ms = args.get(0).integer_value(scope).unwrap_or(0) as u64;
    rt_handle.spawn(async move {
        tokio::time::sleep(tokio::time::Duration::from_millis(ms)).await;
        let _ = tx.send(AsyncOpResult::Delay { id: op_id });
    });
}

pub fn op_fs_read_file<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue,
) {
    let path_val = args.get(0);
    let path = path_val
        .to_string(scope)
        .map(|s| s.to_rust_string_lossy(scope))
        .unwrap_or_default();

    let state_rc = get_runtime_state(scope);

    if permissions::check_permission(scope, &state_rc, false).is_err() {
        return;
    }

    let (op_id, tx, rt_handle, promise) = helpers::prepare_async_op(scope, &state_rc);
    rt_handle.spawn(async move {
        let result = tokio::fs::read_to_string(path).await;
        let text = result.unwrap_or_else(|e| e.to_string());
        let _ = tx.send(AsyncOpResult::Fetch { id: op_id, text });
    });

    retval.set(promise.into());
}

pub fn op_fetch<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue,
) {
    let url = args.get(0).to_rust_string_lossy(scope);

    let state_rc = get_runtime_state(scope);

    if permissions::check_permission(scope, &state_rc, true).is_err() {
        return;
    }

    let (op_id, tx, rt_handle, promise) = helpers::prepare_async_op(scope, &state_rc);
    rt_handle.spawn(async move {
        let res = reqwest::get(url).await;
        let text = match res {
            Ok(res) => res.text().await.unwrap_or_else(|e| e.to_string()),
            Err(e) => e.to_string(),
        };
        let _ = tx.send(AsyncOpResult::Fetch { id: op_id, text });
    });

    retval.set(promise.into());
}

pub fn op_fs_open<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue,
) {
    let state_rc = get_runtime_state(scope);

    if permissions::check_permission(scope, &state_rc, false).is_err() {
        return;
    }

    let path = args.get(0).to_rust_string_lossy(scope);
    match fs::File::open(&path) {
        Ok(file) => {
            let file_state = Arc::new(FileState {
                file: Mutex::new(Some(file)),
            });

            let file_state_ptr = Arc::into_raw(file_state.clone());
            let external = v8::External::new(scope, file_state_ptr as *mut _);

            let file_handle_obj = v8::Object::new(scope);
            let key = match helpers::get_file_state_key(scope, &state_rc) {
                Ok(key) => key,
                Err(_) => return,
            };

            let value_to_set: v8::Local<v8::Value> = external.into();
            println!(
                "[DEBUG] op_fs_open: Value to be set in private field is_external: {}",
                value_to_set.is_external()
            );
            file_handle_obj.set_private(scope, key, value_to_set);
            let retrieved_val = file_handle_obj.get_private(scope, key).expect(
                "Internal error: failed to retrieve private property immediately after setting it",
            );
            println!(
                "[DEBUG] op_fs_open: Retrieved value from private field is_external: {}",
                retrieved_val.is_external()
            );

            let finalizer = Box::new(move || {
                println!("[GC] Finalizer called for file handle. Reconstructing Arc to drop");
                let _ = unsafe { Arc::from_raw(file_state_ptr) };
            });
            let weak_handle =
                v8::Weak::with_guaranteed_finalizer(scope, file_handle_obj, finalizer);
            state_rc
                .borrow_mut()
                .active_file_handles
                .insert(file_state_ptr, weak_handle);

            retval.set(file_handle_obj.into());
        }
        Err(e) => {
            helpers::throw_type_error(scope, &format!("Failed to open file '{}': {}", path, e));
        }
    }
}

pub fn op_file_read<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue,
) {
    println!("[DEBUG] op_file_read: Entered function");
    let state_rc = get_runtime_state(scope);

    if let Some(file_handle_obj) = args.get(0).to_object(scope) {
        match helpers::get_file_state_from_handle(scope, &state_rc, file_handle_obj) {
            Ok(file_state_arc) => {
                std::mem::forget(file_state_arc.clone()); // gc finalizer have to be responsible for the actual drop

                println!("[DEBUG] op_file_read: Successfully got mutable reference to FileState");

                let mut buf = vec![0; 1024];
                println!(
                    "[DEBUG] op_file_read: Created buffer with capacity {}.",
                    buf.capacity()
                );
                let mut file_guard = match file_state_arc.file.lock() {
                    Ok(guard) => guard,
                    Err(_) => {
                        helpers::throw_type_error(scope, "File handle lock was poisoned");
                        return;
                    }
                };
                if let Some(file) = &mut *file_guard {
                    match file.read(&mut buf) {
                        Ok(bytes_read) => {
                            println!(
                                "[DEBUG] op_file_read: Successfully read {} bytes from file.",
                                bytes_read
                            );
                            buf.truncate(bytes_read);
                            println!(
                                "[DEBUG] op_file_read: Buffer truncated to {} bytes.",
                                buf.len()
                            );

                            let maybe_value =
                                v8::String::new_from_utf8(scope, &buf, v8::NewStringType::Normal);

                            if let Some(value) = maybe_value {
                                println!("[DEBUG] op_file_read: Created v8::String from buffer");
                                retval.set(value.into());
                                println!("[DEBUG] op_file_read: Set return value");
                            } else {
                                helpers::throw_type_error(scope, "Failed to decode file content as UTF-8");
                            }
                        }
                        Err(e) => {
                            println!("[DEBUG] op_file_read: Error reading from file: {}", e);
                            helpers::throw_type_error(scope, &format!("Failed to read from file: {}", e));
                        }
                    }
                } else {
                    println!("[DEBUG] op_file_read: File is already closed");
                }
            },
            Err(_) => {}
        }
    }
}

pub fn op_file_close<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: v8::FunctionCallbackArguments,
    _retval: v8::ReturnValue,
) {
    let state_rc = get_runtime_state(scope);
    if let Some(file_handle_obj) = args.get(0).to_object(scope) {
        match helpers::get_file_state_from_handle(scope, &state_rc, file_handle_obj) {
            Ok(file_state_arc) => {
                if let Ok(mut file_guard) = file_state_arc.file.lock() {
                    if file_guard.take().is_some() {
                        println!("[RUNTIME] File closed explicitly by op_file_close");
                    }
                }

                let file_state_ptr = Arc::as_ptr(&file_state_arc);
                state_rc.borrow_mut().active_file_handles.remove(&file_state_ptr); // cancel gc finalizer

                let key = helpers::get_file_state_key(scope, &state_rc).unwrap();
                file_handle_obj.set_private(scope, key, v8::null(scope).into());
            }
            Err(_) => {}
        }
    }
}

pub fn op_read_file_bytes<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue,
) {
    let state_rc = get_runtime_state(scope);

    if permissions::check_permission(scope, &state_rc, false).is_err() {
        return;
    }

    let path = args.get(0).to_rust_string_lossy(scope);
    let mut file = match fs::File::open(&path) {
        Ok(f) => f,
        Err(e) => {
            helpers::throw_type_error(scope, &format!("Failed to open file '{}': {}", path, e));
            return;
        }
    };

    let byte_len = match file.metadata() {
        Ok(meta) => meta.len() as usize,
        Err(e) => {
            helpers::throw_type_error(scope, &format!("Failed to get metadata for file '{}': {}", path, e));
            return;
        }
    };

    let buffer = v8::ArrayBuffer::new(scope, byte_len);
    let backing_store = buffer.get_backing_store();
    let buf_slice = unsafe {
        let ptr = backing_store.data().unwrap().as_ptr() as *mut u8;
        std::slice::from_raw_parts_mut(ptr, byte_len)
    };

    if let Err(e) = file.read_exact(buf_slice) {
        helpers::throw_type_error(scope, &format!("Failed to read file '{}': {}", path, e));
        return;
    }

    let uint8_array = v8::Uint8Array::new(scope, buffer, 0, byte_len).unwrap();
    retval.set(uint8_array.into());
}