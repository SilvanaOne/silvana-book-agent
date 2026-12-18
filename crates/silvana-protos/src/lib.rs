//! The path of this repository's `proto/` directory, for build scripts that compile the protos.
//!
//! As a git build-dependency at a pinned rev, [`DIR`] points into cargo's checkout of that
//! commit, so the build reads the protos of exactly that commit and needs no copy of them.

/// This repository's `proto/` directory, as an absolute path: the protoc include path,
/// with the files at `silvana/<package>/v1/<name>.proto` under it.
pub const DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../proto");

#[cfg(test)]
mod tests {
    #[test]
    fn dir_holds_the_protos() {
        let orderbook = std::path::Path::new(super::DIR).join("silvana/orderbook/v1/orderbook.proto");
        assert!(orderbook.is_file(), "{} is missing", orderbook.display());
    }
}
