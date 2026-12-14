//! Direct HTTP API `Step` model runner for Anthropic Messages, OpenAI Chat Completions, OpenAI Responses, and Google Gemini Native APIs.
//!
//! Security boundary: no VM, host filesystem, or shell exists on this path. The runner sends
//! assembled messages only to configured `ApiEndpoint`s (`https` or loopback IP `http`), checks
//! `ActiveCheck` before and after reading the provider key, fails closed with fixed vocabulary
//! codes if the key appears anywhere in the response, and never executes tools directly.

mod endpoint;
mod names;
mod runner;
pub(crate) mod scan;
pub(crate) mod transport;
pub(crate) mod wire;

pub use endpoint::ApiEndpoint;
pub use runner::{ApiRunner, ApiSettings, Effort, LimitField};
pub use transport::ApiClient;
pub use wire::{ApiKind, valid_gemini_model};

#[cfg(test)]
mod tests;
#[cfg(test)]
mod wire_tests;
