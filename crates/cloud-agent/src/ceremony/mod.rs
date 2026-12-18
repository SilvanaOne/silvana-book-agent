//! Root ceremonies: the request prepared online, signed on the offline machine that holds the
//! roots, then finished online.

pub mod airgap;
pub mod daemon;
pub mod entry;
pub mod flow;
pub mod recovery;
#[cfg(test)]
mod test_support;
