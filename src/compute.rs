//! The compute execution host shared by the frameworks: where expensive work
//! runs and how it is cancelled.
//!
//! Native targets run a task on a background thread, off the UI thread. The
//! web (`wasm32-unknown-unknown`) has one thread and no OS threads to spawn, so
//! each task carries a [`WasmTaskPolicy`]:
//!
//! - [`WasmTaskPolicy::Inline`]: bounded work runs synchronously on the UI
//!   thread when the task is spawned (one evaluation, one file write);
//! - [`WasmTaskPolicy::Unsupported`]: work that sleeps, waits indefinitely, or
//!   needs a real worker is rejected on the web until a Worker host exists.
//!
//! Both the workbench runtime (`TaskManager`) and the nanobot job queue share
//! this policy rather than each deciding what wasm can do. The Worker / remote
//! RPC hosts land in this module behind the same contract.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

/// How a compute task behaves on the web (wasm32), where no OS threads exist.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WasmTaskPolicy {
    /// The task cannot run on the web: reject it.
    Unsupported,
    /// Run the job synchronously on the UI thread when it is spawned.
    ///
    /// Only for bounded work: the job must return promptly. A job that sleeps
    /// or waits indefinitely must stay [`WasmTaskPolicy::Unsupported`].
    Inline,
}

/// The execution a build will actually use for one task.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskExecution {
    /// Run the job on a background thread (desktop).
    Thread,
    /// Run the job synchronously on the caller's thread (web inline).
    Inline,
    /// This target has no way to run the task.
    Unavailable,
}

/// Resolve a task's web policy against the current build target.
///
/// On native targets the policy is irrelevant: a thread is always available.
/// On wasm32 it decides between the inline UI-thread run and rejection.
#[must_use]
pub fn task_execution(web: WasmTaskPolicy) -> TaskExecution {
    #[cfg(target_arch = "wasm32")]
    {
        match web {
            WasmTaskPolicy::Inline => TaskExecution::Inline,
            WasmTaskPolicy::Unsupported => TaskExecution::Unavailable,
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = web;
        TaskExecution::Thread
    }
}

/// Identifies one compute request. The caller allocates it; every event for
/// that request carries the same id, so replies may arrive out of order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RequestId(pub u64);

/// A control message from the UI side to the compute side.
///
/// This is the transport-neutral control plane for a Worker or remote engine
/// host. Binary payloads (a baked mesh, a document snapshot) do not travel
/// inside this JSON frame: the transport sends them beside it as transferable
/// buffers, so the browser copies no bytes. Each domain owns its binary codec
/// (for example `cad_render::mesh_wire` for a scene mesh); the framework only
/// carries the control frames.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ComputeRequest {
    /// Start `method` with JSON `arguments`; the result is identified by `id`.
    Call {
        id: RequestId,
        method: String,
        arguments: serde_json::Value,
    },
    /// Ask the compute side to stop request `id` (cooperative).
    Cancel { id: RequestId },
}

/// One event from the compute side for a request.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ComputeEvent {
    Progress {
        id: RequestId,
        fraction: Option<f32>,
        stage: Option<String>,
    },
    Log {
        id: RequestId,
        message: String,
    },
    Finished {
        id: RequestId,
        outcome: ComputeOutcome,
    },
}

/// How a compute request ended.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ComputeOutcome {
    Ok { result: serde_json::Value },
    Failed { error: String },
    Cancelled,
}

/// The cooperative cancellation flag shared by a task's owner and its worker.
///
/// Cloning shares the same flag: cancelling one clone is visible through every
/// other. A task checks it at safe points and returns a cancellation failure.
#[derive(Clone, Debug, Default)]
pub struct CancelFlag {
    flag: Arc<AtomicBool>,
}

impl CancelFlag {
    /// A fresh, uncancelled flag.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Ask the task to stop.
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::Relaxed);
    }

    /// Whether a stop was requested.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::Relaxed)
    }

    /// Check the flag at a cancellation point.
    pub fn check(&self) -> Result<(), Cancelled> {
        if self.is_cancelled() {
            Err(Cancelled)
        } else {
            Ok(())
        }
    }
}

/// The task observed a cancellation request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cancelled;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cancel_flag_is_shared_across_clones() {
        let flag = CancelFlag::new();
        let worker = flag.clone();
        assert!(!worker.is_cancelled());
        assert_eq!(flag.check(), Ok(()));

        flag.cancel();
        assert!(worker.is_cancelled());
        assert_eq!(worker.check(), Err(Cancelled));
    }

    #[test]
    fn compute_control_frames_round_trip_as_json() {
        let request = ComputeRequest::Call {
            id: RequestId(7),
            method: "eval_scene".to_string(),
            arguments: serde_json::json!({ "revision": 3 }),
        };
        let json = serde_json::to_string(&request).expect("encode");
        assert!(json.contains("\"type\":\"call\""), "{json}");
        assert_eq!(serde_json::from_str::<ComputeRequest>(&json).expect("decode"), request);

        let cancel = ComputeRequest::Cancel { id: RequestId(7) };
        let json = serde_json::to_string(&cancel).expect("encode");
        assert_eq!(serde_json::from_str::<ComputeRequest>(&json).expect("decode"), cancel);

        let events = [
            ComputeEvent::Progress {
                id: RequestId(7),
                fraction: Some(0.5),
                stage: Some("mesh".to_string()),
            },
            ComputeEvent::Log {
                id: RequestId(7),
                message: "built".to_string(),
            },
            ComputeEvent::Finished {
                id: RequestId(7),
                outcome: ComputeOutcome::Ok {
                    result: serde_json::json!({ "objects": 1 }),
                },
            },
            ComputeEvent::Finished {
                id: RequestId(7),
                outcome: ComputeOutcome::Failed {
                    error: "kernel refused".to_string(),
                },
            },
            ComputeEvent::Finished {
                id: RequestId(7),
                outcome: ComputeOutcome::Cancelled,
            },
        ];
        for event in events {
            let json = serde_json::to_string(&event).expect("encode");
            assert_eq!(serde_json::from_str::<ComputeEvent>(&json).expect("decode"), event);
        }
    }

    #[test]
    fn task_execution_honours_the_target() {
        if cfg!(target_arch = "wasm32") {
            assert_eq!(task_execution(WasmTaskPolicy::Inline), TaskExecution::Inline);
            assert_eq!(
                task_execution(WasmTaskPolicy::Unsupported),
                TaskExecution::Unavailable
            );
        } else {
            assert_eq!(
                task_execution(WasmTaskPolicy::Inline),
                TaskExecution::Thread
            );
            assert_eq!(
                task_execution(WasmTaskPolicy::Unsupported),
                TaskExecution::Thread
            );
        }
    }
}
