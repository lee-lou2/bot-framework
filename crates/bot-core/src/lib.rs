//! Shared data vocabulary, port traits, and deterministic algorithms across all bot crates.
//!
//! Implementations live in their owning crates; `bot-core` has no `bot-*` dependencies.
//!
//! | Category | Modules |
//! |---|---|
//! | Data vocabulary | `id`, `command`, `state`, `profile`, `access`, `identity`, `grant`, `pass`, `mcp`, `install`, `attachments`, `media`, `pictures`, `builtin`, `memory` |
//! | Port traits | `port` (core), `auth` (`AuthResolver`, `CredentialStore`), `active`, `ledger`, `intake`, `schedule`, `manage`, `admin`, `trace`, `issue`, `sandbox` (model VM), `memory` (`Embedder`, `MemoryJudge`), `knowledge` (`KnowledgePort`), `guard` (`GuardPort`) |
//! | Adapter contracts | `slack`, `cards` (owner-DM approval cards), `api` (OpenAI-compatible ingress), `cli` (VM model CLI invocation, not CLI ingress) |
//! | Bit-exact algorithms | `cron`, `canon` (RFC 8785), `json` (strict parser), `math` (scaled-decimal arithmetic), `scope`, `random`, `redact`, `text` |
//!
//! `tool_env` is private; its functions are re-exported from `profile`.
//! See `docs/glossary.md` for overloaded terms (e.g., `port::Reply<'a, T>` is an async return alias, not a chat reply).
pub mod access;
pub mod active;
pub mod admin;
pub mod api;
pub mod attachments;
pub mod auth;
pub mod builtin;
pub mod canon;
pub mod cards;
pub mod cli;
pub mod command;
pub mod cron;
pub mod grant;
pub mod guard;
pub mod id;
pub mod identity;
pub mod install;
pub mod intake;
pub mod issue;
pub mod json;
pub mod knowledge;
pub mod ledger;
pub mod manage;
pub mod math;
pub mod mcp;
pub mod media;
pub mod memory;
pub mod pass;
pub mod pictures;
pub mod port;
pub mod profile;
pub mod random;
pub mod redact;
pub mod sandbox;
pub mod schedule;
pub mod scope;
pub mod slack;
pub mod state;
pub mod text;
mod tool_env;
pub mod trace;
