//! Executes the model and tool actions the Session state machine selects: one run at a time, on an
//! `ExecutionControl` that interrupts and shutdown cancel, with host-controlled stable boundaries.
pub mod model;
pub mod observe;
mod run;
pub mod tool;

pub use crate::utils::control::ExecutionControl;
pub use observe::deliver_new_events;
pub use run::{BoundaryResult, RunBoundary, run_with_boundary};
pub use run::{Companion, NoBoundary, StepOutcome, Steps, run, run_scoped};
