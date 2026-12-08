//! # Protobuf Conversion
//!
//! Translation between [`solti_model`] and the generated `solti.task.v1` and
//! `solti.agent.v1` messages.
//!
//! | Module      | Direction     | Values                          |
//! |-------------|---------------|---------------------------------|
//! | `task`      | Both          | Desired manifest, observed status |
//! | `spec`      | From wire     | Task spec                       |
//! | `workload`  | From wire     | Extension workloads             |
//! | `policy`    | From wire     | Restart, backoff, admission     |
//! | `selector`  | From wire     | Labels and runner selector      |
//! | `phase`     | To wire       | Task phase                      |
//! | `condition` | To wire       | Reconciliation condition        |
//! | `run`       | To wire       | Finished run                    |
//! | `output`    | To wire       | Captured output                 |
//! | `time`      | To wire       | Unix millisecond timestamps     |

mod condition;
mod output;
mod phase;
mod policy;
mod run;
mod selector;
mod spec;
mod task;
mod time;
mod workload;

#[allow(unused_imports, reason = "consumed by the sync loop in a later task")]
pub(crate) use output::output_to_record;
#[allow(unused_imports, reason = "consumed by the sync loop in a later task")]
pub(crate) use run::run_to_proto;
#[allow(unused_imports, reason = "consumed by the sync loop in a later task")]
pub(crate) use task::{manifest_from_proto, status_to_proto};
