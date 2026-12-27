# Dekopon JSON and CSV patches

This directory is the complete `rustpython-stdlib 0.5.0` crates.io source
(original archive SHA-256 `8bc63d93c8a860f2b7a9a07e2e57af1101376e7b9956e1557ca2e2b8e71157f8`),
with provider-local fixes to the native `_json` and `_csv` modules, under RustPython's MIT license.
`src/json/machinery.rs` keeps its own BSD 2-Clause notice. An upgrade has to carry over these fixes,
unless upstream has them.

- `src/json.rs`: `parse_number` took a sign anywhere in a number and an exponent with no digits, then
  unwrapped the failed parse, so `json.loads("[1-2]")` aborted the component. The new `number_len` measures a
  number by JSON's grammar, as `NUMBER_RE` in the frozen `json/scanner.py` does. What follows the number
  is left for the caller, which raises `JSONDecodeError`.
- `src/json/machinery.rs`: the `ESCAPE_CHARS` entries for U+000B and U+001B were `\u000` and `\u001`,
  each a digit short. They are now `\u000b` and `\u001b`.
- `src/csv.rs` reads a complete record across iterator items, counts physical lines and applies
  `skipinitialspace` only at field boundaries. With `QUOTE_NONE`, the writer escapes special
  characters or raises `csv.Error` before writing any part of an unrepresentable row.
