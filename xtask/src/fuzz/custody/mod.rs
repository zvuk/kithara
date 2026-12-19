//! Custody of fuzz evidence: one sealed envelope per invocation, checked by a
//! consumer that never saw the worker that produced it.

mod acceptance;
mod command;
mod manifest;

pub(crate) use command::{CustodyArgs, run};
pub(crate) use manifest::{CollectionStatus, Custody, collect};
