//! Product infrastructure shared by the rcad frameworks: where user files
//! live ([`storage`]), how they are picked without an OS dialog
//! ([`picker`]), the browser's origin-private file system ([`opfs`]), and
//! whole-file replacement that never risks the previous content
//! ([`atomic`]).
//!
//! Zero gpui by design: the frameworks render their own overlays; this crate
//! carries the state machines and the file-system layer they both share.

pub mod assets;
pub mod auth_code;
pub mod compute;
pub mod crash_probe;
pub mod design_lock;
pub mod entitlement_refresh;
pub mod oauth;
pub mod pack;
pub mod picker;
pub mod selfcheck;
pub mod settings;
pub mod storage;
pub mod supabase;
pub mod wasm_plugin;

#[cfg(not(target_family = "wasm"))]
pub mod atomic;
pub mod diagnostics;

#[cfg(target_family = "wasm")]
pub mod opfs;

#[cfg(target_arch = "wasm32")]
pub mod local_storage;

#[cfg(target_arch = "wasm32")]
pub mod web_worker;

#[cfg(not(target_family = "wasm"))]
pub use atomic::write as atomic_write;
pub use diagnostics::{
    crash_report, panic_message, section, utc, utc_rfc3339, utc_stamp, CRASH_LOG_BYTES,
    KEPT_LOGS, MAX_LOG_BYTES, MAX_REPORTS_PER_SESSION, REPORTED_LOG_BYTES,
};
#[cfg(not(target_family = "wasm"))]
pub use diagnostics::{now_secs, tail, RollingFile};
pub use entitlement_refresh::{EntitlementAnswer, EntitlementSource, RefreshSchedule, SessionGrace};

pub use assets::{AssetSource, ChainedAssets, StaticAssets};
pub use auth_code::{code_challenge, read_callback, Callback, CallbackEnd};
pub use compute::{
    task_execution, CancelFlag, Cancelled, ComputeEvent, ComputeOutcome, ComputeRequest,
    NoWorkerHost, RequestId, TaskExecution, WasmTaskPolicy, WorkerEvent, WorkerEventSink,
    WorkerJob, WorkerTaskHost,
};
#[cfg(not(target_family = "wasm"))]
pub use crash_probe::{probe_dir, run_phase, ProbeFailure, ProbePhase};
#[cfg(not(target_family = "wasm"))]
pub use auth_code::{read_callback_query, respond};
pub use oauth::{
    classify_poll_error, device_authorization_form, token_poll_form, PollError, DEVICE_CODE_GRANT,
};
pub use pack::pack_tree;
pub use picker::FilePicker;
pub use selfcheck::{report, Check, Summary};
pub use settings::{Settings, SettingsStore};
pub use supabase::{current_path, Account, Config, Poll, SignInRequest, SupabaseAccount};
pub use storage::{
    failed, has_extension, join_key, sha256, split_file_name, with_extension, Entry, FileStamp,
    Location, Storage, StorageFuture, StorageProvider,
};
#[cfg(target_arch = "wasm32")]
pub use web_worker::WebWorkerHost;
