//! Traits an embedder implements to supply tools, network and rules.

mod budget;
mod host;
mod network;
mod op;
mod policy;

pub use budget::{Budget, Charge};
pub use host::{Caller, Calling, Host, OutboxEntry};
pub use network::{FetchRequest, FetchResponse, Network, method_effect};
pub use op::Op;
pub use policy::{Policy, Verdict};
