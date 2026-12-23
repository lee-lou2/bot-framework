//! Authenticated ingress, private DM routing, and reply delivery across CLI, Slack, Telegram, and HTTP adapters.
//!
//! Every adapter follows the same ingress sequence: `verify → normalize → durable accept → ack`.
pub mod active;
mod bounded;
mod card;
pub(crate) mod chat;
pub mod cli;
pub mod copy;
pub mod delivery;
pub mod entrance;
pub mod host;
pub mod http;
pub mod identity;
mod image;
pub mod inbound;
pub mod ingress;
mod limits;
pub mod mapping;
pub mod observe;
pub mod reply;
pub mod routes;
pub mod schedule_routes;
pub mod slack;
mod stop;
pub mod telegram;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
mod trigger;

pub use limits::Limits;
