use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io::{self, BufRead, Read, Write},
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Arc, Mutex, PoisonError},
    thread,
};
use wu_plus_subversion_provider::{Cancellation, RpcError, handle};
use zeroize::Zeroizing;

const MAX_REQUEST: usize = 16 * 1024 * 1024;
const MAX_PENDING: usize = 16;

fn send(response: Value) {
    let mut stdout = io::stdout().lock();
    if let Err(error) = writeln!(stdout, "{response}")
        && error.kind() != io::ErrorKind::BrokenPipe
    {
        eprintln!("Unable to send an SVN provider response: {error}");
    }
}

fn respond(id: u64, result: Result<Value, RpcError>) {
    match result {
        Ok(result) => send(json!({"jsonrpc":"2.0","id":id,"result":result})),
        Err(error) => send(
            json!({"jsonrpc":"2.0","id":id,"error":{"code":-32000,"message":error.message,"data":{"kind":error.kind,"exit_code":error.exit_code}}}),
        ),
    }
}

type Pending = Arc<Mutex<HashMap<u64, Cancellation>>>;

struct ActiveRequest {
    id: u64,
    pending: Pending,
}

impl Drop for ActiveRequest {
    fn drop(&mut self) {
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.id);
    }
}

fn main() {
    let arguments = std::env::args().skip(1).collect::<Vec<_>>();
    let interactive_result = match arguments.as_slice() {
        [operation, url] if operation == "--verify-certificate" => {
            Some(wu_plus_subversion_provider::verify_certificate(url))
        }
        [operation, root, path] if operation == "--resolve-interactively" => Some(
            wu_plus_subversion_provider::resolve_interactively(std::path::Path::new(root), path),
        ),
        [] => None,
        _ => Some(Err(RpcError::new(
            "invalid_request",
            "Unknown SVN provider command.",
        ))),
    };
    if let Some(result) = interactive_result {
        let code = result.unwrap_or_else(|error| {
            eprintln!("{}", error.message);
            1
        });
        std::process::exit(code);
    }
    let pending = Pending::default();
    let mut workers = Vec::new();
    let mut stdin = io::stdin().lock();
    loop {
        let mut line = Zeroizing::new(String::new());
        match (&mut stdin)
            .take((MAX_REQUEST + 2) as u64)
            .read_line(&mut line)
        {
            Ok(0) => break,
            Ok(_) => {}
            Err(error) => {
                eprintln!("Unable to read an SVN provider request: {error}");
                break;
            }
        }
        if line.trim_end_matches(['\r', '\n']).len() > MAX_REQUEST || !line.ends_with('\n') {
            eprintln!("An SVN provider request exceeded the framing limit or was truncated.");
            break;
        }
        let Ok(mut request) = serde_json::from_str::<Value>(&line) else {
            send(
                json!({"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"Invalid JSON."}}),
            );
            continue;
        };
        drop(line);
        let id = request["id"].as_u64();
        let method = request["method"].as_str().unwrap_or_default();
        let mut active = pending.lock().unwrap_or_else(PoisonError::into_inner);
        if method == "$/cancelRequest" {
            if let Some(id) = request["params"]["id"].as_u64()
                && let Some(request) = active.get(&id)
            {
                request.cancel();
            }
            continue;
        }
        let Some(id) = id else { continue };
        if request["jsonrpc"] != "2.0" || method.is_empty() {
            drop(active);
            respond(
                id,
                Err(RpcError::new(
                    "invalid_request",
                    "Expected a JSON-RPC 2.0 request.",
                )),
            );
            continue;
        }
        if active.contains_key(&id) || active.len() >= MAX_PENDING {
            drop(active);
            respond(
                id,
                Err(RpcError::new("busy", "Too many pending SVN requests.")),
            );
            continue;
        }
        let cancellation = Cancellation::default();
        active.insert(id, cancellation.clone());
        drop(active);
        let method = method.to_owned();
        let params = request
            .get_mut("params")
            .map(Value::take)
            .unwrap_or_default();
        let active = ActiveRequest {
            id,
            pending: pending.clone(),
        };
        let worker = thread::Builder::new().spawn(move || {
            let mutates = method == "write" && params["dry_run"].as_bool() != Some(true);
            let result = catch_unwind(AssertUnwindSafe(|| handle(&method, params, &cancellation)))
                .unwrap_or_else(|_| {
                    let kind = if mutates { "uncertain" } else { "provider" };
                    Err(RpcError::new(
                        kind,
                        "The SVN provider failed while handling the request.",
                    ))
                });
            drop(active);
            respond(id, result);
        });
        workers.retain(|worker: &thread::JoinHandle<()>| !worker.is_finished());
        match worker {
            Ok(worker) => workers.push(worker),
            Err(error) => {
                eprintln!("Unable to start an SVN provider worker: {error}");
                respond(
                    id,
                    Err(RpcError::new(
                        "busy",
                        "Unable to start an SVN provider worker.",
                    )),
                );
            }
        }
    }
    for request in pending
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .values()
    {
        request.cancel();
    }
    for worker in workers {
        if worker.join().is_err() {
            eprintln!("An SVN provider worker stopped unexpectedly.");
        }
    }
}
