# Dekopon reproducibility and sandbox patch

This directory is the complete `rustpython-vm 0.5.0` crates.io source
(original archive SHA-256 `1880770161cef896bf9c7e065dae574e3b4c3cf6172e485f1ce86f0483816ab2`),
with provider-local changes, under RustPython's MIT license: a reproducibility fix in `build.rs`, a sandbox
fix in `src/stdlib/_abc.rs`, and the reference count and memory changes below. An upgrade has to carry over all of them.

The upstream build script writes every environment variable of the build process into
`_sysconfigdata` (`sysvars! { ... }`) and stamps the crate with `git describe` of whatever
repository contains it. Both put machine-local paths and checkout state into the shipped
component, so two builds of one commit differ and the component embeds the build directory.
The patched script writes an empty table and constant git stamps.

One sandbox fix is also applied, in `src/stdlib/_abc.rs`: step 6 of `_abc_subclasscheck` reads
the ABC's internal `subclasses` list instead of calling `cls.__subclasses__()` by attribute. The
provider removes the Python-visible `type.__subclasses__` after trusted setup, and the attribute
call then failed every ABC check that missed the caches (`random.sample`, `collections.Counter`,
`statistics.mode`). The list never reaches Python.

## Reference count

`src/object/refcount.rs` replaces `rustpython-common`'s `RefCount` in `src/object/core.rs`. Upstream leaves
15 bits for the strong count on wasm32, so the 32,768th reference to one object aborted. This one has 29.

## Running out of memory

Rust aborts when an allocation fails, which the host reports as a trap. `src/memory.rs` explains the checks
that raise `MemoryError` before that. They are called from:

- `src/vm/mod.rs` and `src/frame.rs`: the periodic check in the eval loop and native iteration, `map_slice`, f-strings;
- `src/sequence.rs`, `src/sliceable.rs`, `src/dict_inner.rs`, `src/protocol/iter.rs`, `src/utils.rs`: repeat,
  slice, dict growth, iteration, container `repr`;
- `src/builtins/{bytearray,bytes,int,list,str}.rs`, `src/bytes_inner.rs`, `src/byte.rs`, `src/anystr.rs`: growth,
  copies, concatenation, `join`, splits, `<<` and `**`;
- `src/stdlib/_io.rs`: in-memory streams.

`src/builtins/genericalias.rs` only follows a changed signature. `src/lib.rs` and `src/object/mod.rs` declare the modules.

Two upstream steps copied a container's contents when memory is shortest, and no longer do:

- `clear` in `src/builtins/{list,tuple}.rs` hands its buffer over when an object is freed;
- `src/gc_state.rs` visits children in place (`gc_visit_referents`, also used by `src/stdlib/gc.rs`) instead of
  keeping a pointer to each, and skips children that cannot be collected. That copy guarded against other threads, so **it has to come back if the
  `threading` feature is ever enabled**.

Nothing else changed.
