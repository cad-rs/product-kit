//! Module-Worker [`WorkerTaskHost`]: one Worker per plugin job, terminated on
//! finish, cancel or wall-clock timeout. Handles live in a thread-local map
//! because `web_sys::Worker` is `!Send`/`!Sync`.
//!
//! main -> worker: `{ id, method: "plugin.invoke", arguments }`.
//! worker -> main: `{ type: "control", event }` or `{ type: "blob", data }`.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use wasm_bindgen::closure::Closure;
use wasm_bindgen::prelude::*;
use wasm_bindgen::JsCast;
use web_sys::{MessageEvent, Worker, WorkerOptions, WorkerType};

use crate::compute::{
    ComputeEvent, ComputeOutcome, RequestId, WorkerEvent, WorkerEventSink, WorkerJob,
    WorkerTaskHost,
};

thread_local! {
    static WORKERS: RefCell<HashMap<u64, Worker>> = RefCell::new(HashMap::new());
    /// Active wall-clock timeout handles, keyed by job id.
    static TIMEOUTS: RefCell<HashMap<u64, i32>> = RefCell::new(HashMap::new());
}

/// The product's Worker host. `urls` maps a plugin id to its Worker script.
pub struct WebWorkerHost {
    urls: HashMap<String, String>,
    timeouts_ms: HashMap<String, u32>,
}

impl WebWorkerHost {
    pub fn new(urls: HashMap<String, String>) -> Self {
        Self {
            urls,
            timeouts_ms: HashMap::new(),
        }
    }

    /// Install per-plugin wall-clock budgets (ms). A worker that exceeds its
    /// budget is terminated and the job finishes with a structured failure.
    pub fn with_timeouts(mut self, timeouts_ms: HashMap<String, u32>) -> Self {
        self.timeouts_ms = timeouts_ms;
        self
    }
}

fn field_string(value: &JsValue, field: &str) -> Option<String> {
    js_sys::Reflect::get(value, &JsValue::from_str(field))
        .ok()
        .and_then(|value| value.as_string())
}

fn clear_timeout(id: u64) {
    let handle = TIMEOUTS.with(|timeouts| timeouts.borrow_mut().remove(&id));
    if let (Some(handle), Some(window)) = (handle, web_sys::window()) {
        let _ = window.clear_timeout_with_handle(handle);
    }
}

fn terminate(id: u64) {
    clear_timeout(id);
    WORKERS.with(|workers| {
        if let Some(worker) = workers.borrow_mut().remove(&id) {
            let _ = worker.terminate();
        }
    });
}

impl WorkerTaskHost for WebWorkerHost {
    fn submit(&self, job: WorkerJob, events: WorkerEventSink) -> Result<(), String> {
        let plugin_id = job
            .arguments
            .get("plugin_id")
            .and_then(|value| value.as_str())
            .ok_or_else(|| "plugin job has no plugin_id".to_string())?;
        let url = self
            .urls
            .get(plugin_id)
            .ok_or_else(|| format!("no Worker registered for {plugin_id}"))?
            .clone();
        let timeout_ms = self.timeouts_ms.get(plugin_id).copied();
        let options = WorkerOptions::new();
        options.set_type(WorkerType::Module);
        let worker = Worker::new_with_options(&url, &options)
            .map_err(|error| format!("worker {url}: {error:?}"))?;
        let id = job.id.0;
        let sink = events;
        let events: Rc<dyn Fn(WorkerEvent)> = Rc::new(move |event| sink(event));
        let message_events = events.clone();
        let on_message = Closure::<dyn FnMut(MessageEvent)>::new(move |event: MessageEvent| {
            let data = event.data();
            match field_string(&data, "type").as_deref() {
                Some("control") => {
                    let event_json = field_string(&data, "event").unwrap_or_default();
                    if let Ok(parsed) = serde_json::from_str::<ComputeEvent>(&event_json) {
                        let finished = matches!(parsed, ComputeEvent::Finished { .. });
                        if let ComputeEvent::Finished { outcome, .. } = &parsed {
                            match outcome {
                                ComputeOutcome::Ok { result } => {
                                    // An err ENVELOPE rides an Ok outcome: the
                                    // command completed but refused the input.
                                    // Log its error instead of a misleading
                                    // "ok" fallback.
                                    let envelope_ok = result
                                        .get("ok")
                                        .and_then(|value| value.as_bool())
                                        .unwrap_or(true);
                                    if envelope_ok {
                                        let text = result
                                            .get("text")
                                            .and_then(|value| value.as_str())
                                            .unwrap_or("ok");
                                        web_sys::console::log_1(
                                            &format!("plugin: {text}").into(),
                                        );
                                    } else {
                                        let error = result
                                            .get("error")
                                            .and_then(|value| value.as_str())
                                            .unwrap_or("unknown");
                                        web_sys::console::warn_1(
                                            &format!("plugin error: {error}").into(),
                                        );
                                    }
                                }
                                ComputeOutcome::Failed { error } => {
                                    web_sys::console::warn_1(
                                        &format!("plugin failed: {error}").into(),
                                    );
                                }
                                ComputeOutcome::Cancelled => {}
                            }
                        }
                        message_events(WorkerEvent::Control(parsed));
                        if finished {
                            terminate(id);
                        }
                    }
                }
                Some("blob") => {
                    if let Ok(buffer) = js_sys::Reflect::get(&data, &"data".into()) {
                        let bytes = js_sys::Uint8Array::new(&buffer).to_vec();
                        web_sys::console::log_1(
                            &format!("plugin blob: {} bytes", bytes.len()).into(),
                        );
                        message_events(WorkerEvent::Blob(bytes));
                    }
                }
                _ => {}
            }
        });
        worker.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
        on_message.forget();
        WORKERS.with(|workers| workers.borrow_mut().insert(id, worker.clone()));

        let payload = serde_json::json!({
            "id": id,
            "method": job.method,
            "arguments": job.arguments,
        })
        .to_string();
        let message = match js_sys::JSON::parse(&payload) {
            Ok(value) => value,
            Err(error) => {
                terminate(id);
                return Err(format!("encode job: {error:?}"));
            }
        };
        if let Err(error) = worker.post_message(&message) {
            terminate(id);
            return Err(format!("post to {url}: {error:?}"));
        }

        if let Some(timeout_ms) = timeout_ms {
            let timeout_events = events.clone();
            let timeout_cb = Closure::<dyn FnMut()>::once_into_js(move || {
                let active = WORKERS.with(|workers| workers.borrow().contains_key(&id));
                if !active {
                    return;
                }
                terminate(id);
                let error = format!("plugin exceeded its time budget ({timeout_ms} ms)");
                web_sys::console::warn_1(&format!("plugin: {error}").into());
                timeout_events(WorkerEvent::Control(ComputeEvent::Finished {
                    id: RequestId(id),
                    outcome: ComputeOutcome::Failed { error },
                }));
            });
            if let Some(window) = web_sys::window() {
                if let Ok(handle) = window.set_timeout_with_callback_and_timeout_and_arguments_0(
                    timeout_cb.unchecked_ref(),
                    timeout_ms.min(i32::MAX as u32) as i32,
                ) {
                    TIMEOUTS.with(|timeouts| {
                        timeouts.borrow_mut().insert(id, handle);
                    });
                }
            }
        }
        Ok(())
    }

    fn cancel(&self, id: RequestId) {
        terminate(id.0);
    }
}
