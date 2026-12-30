//! Transactional AgentReport ingestion for the first Inventory vertical slice.
//!
//! The stages of one Report live in their own modules: [`boundary`] admits the
//! request, [`admission`] decides the whole-Report verdict, [`ingest`] runs the transaction, [`receipt`] builds the receipt or
//! rejection, [`clock`] places observations on the Server clock, [`projection`],
//! [`peers`] and [`crate::block_history`] write what the Report observed, [`network`]
//! recomputes the Observed Network Head, and [`transfer`] resolves Node
//! transfers between Agents.

mod admission;
#[cfg(test)]
mod block_history_tests;
mod boundary;
mod clock;
mod group_commit;
mod ingest;
mod network;
mod peers;
mod projection;
mod receipt;
mod state_cache;
#[cfg(test)]
mod test_helpers;
mod transfer;

use admission::*;
use clock::*;
use group_commit::*;
use ingest::*;
use network::*;
use peers::*;
use projection::*;
use receipt::*;
use state_cache::*;
use transfer::*;

pub(crate) use boundary::{router, router_v2};
pub(crate) use group_commit::SqliteGroupCommit;
pub(crate) use projection::component_storage_key;
pub(crate) use state_cache::IngestionStateCache;
