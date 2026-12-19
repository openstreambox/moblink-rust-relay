//! Lends the modems of a box to streams on its network: one relay per modem
//! and stream, started and stopped as modems and routes come and go.
//!
//! Sockets are tied to their network interface. No routes and no routing rules
//! are touched.

pub mod command;
mod meter;
mod modems;
mod notify;
mod plan;
mod route;
pub mod settings;
pub mod status;
mod supervisor;
