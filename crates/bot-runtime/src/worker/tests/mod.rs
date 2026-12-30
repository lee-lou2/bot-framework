//! Worker unit test suite covering step checkpointing, resume, delegation, cancellation, and concurrency.

mod approval_end;
mod delegate_refusal;
mod delivery;
mod fake_ledger;
mod fake_runs;
mod fakes;
mod fallback;
mod guard_envelope;
mod guard_extensions;
mod guard_parity;
mod knowledge_and_guard;
mod lifecycle;
mod memory_judge;
mod outcome;
mod recall;
mod reply_and_parallel;
mod session;
mod shutdown;
mod step_usage;
mod steps;
mod tool_search;
