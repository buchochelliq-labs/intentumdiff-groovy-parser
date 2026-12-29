# Third-party notices

This repository vendors patched third-party crates under `patches/` (build-script
stabilization; see each directory's own license file): the base build chain
(`quote`, `serde_core`, `serde_json`, `zmij`, `wit-bindgen-rust-macro`, `tree-sitter`)
and, where present, this language's grammar crate(s):

- `dekobon-tree-sitter-groovy`: [dekobon/tree-sitter-groovy](https://github.com/dekobon/tree-sitter-groovy)
  0.9.0, commit `efda61e0be1887866c190f9fac32f02968198db1`. MIT or Apache-2.0; both texts are in
  `patches/dekobon-tree-sitter-groovy/`.

All other dependencies are consumed unmodified from crates.io under their declared licenses.
