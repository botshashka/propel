//! Host networking: the per-VM network slots ([`slots`]) and the `host` address forwarder
//! ([`forward`]) (spec §4.3).

pub mod forward;
pub mod groups;
pub mod slots;
