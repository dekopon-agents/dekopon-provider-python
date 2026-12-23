pub(crate) const SCRIPT_BYTES: usize = 65_536;
/// Text a script prints, which a model reads, and a child script's stderr.
pub(crate) const STDOUT_BYTES: usize = 65_536;
/// A child script's stdout, which only the calling script reads.
pub(crate) const CHILD_STDOUT_BYTES: usize = 4 * 1_048_576;
pub(crate) const YAML_BYTES: usize = 65_536;
pub(crate) const SAFE_VALUE_BYTES: usize = 131_072;
pub(crate) const DIAGNOSTIC_BYTES: usize = 2_048;
/// Largest single broker-entropy draw (`_urandom`, `secrets.token_bytes`) or its
/// `getrandbits` equivalent in bytes; a script cannot size an allocation beyond it.
pub(crate) const ENTROPY_BYTES: usize = 1_048_576;
pub(crate) const MAX_DEPTH: usize = 32;
pub(crate) const MAX_NODES: usize = 10_000;
pub(crate) const PYTHON_RECURSION: usize = 200;
pub(crate) const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;
pub(crate) const HASH_SEED: u32 = 0xdec0_50a5;
