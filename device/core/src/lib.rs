//! `rm-bridge-core`: formally verifiable, `#![no_std]`, zero-allocation
//! protocol codec, session FSM, bounded outbound queue, and file-event
//! coalescer for `remarkable-bridge`.

#![no_std]
#![forbid(unsafe_code)]

pub mod coalesce;
pub mod fsm;
#[cfg(kani)]
mod kani_proofs;
pub mod protocol;
pub mod queue;
pub mod ui_fsm;
