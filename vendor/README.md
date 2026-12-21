# Argus headless components

[Argus at ceb72be](https://github.com/KarpelesLab/argus/tree/ceb72beaba1c2f4b24d237b271fedac956752bb7/crates) supplies the browser tokenizer, entity handling, tree builder, DOM arena and serializer. The Rust files in [argus-dom](argus-dom/src) and [argus-html](argus-html/src) match the corresponding source directories at that revision. Their local manifests supply the upstream workspace metadata and restrict dependencies to these two crates. Each package includes the original MIT license.

Refresh both directories together. Compare the source bytes to the pinned commit and verify both license files. Run the [dependency checks](../docs/v2/DEPENDENCIES.md) and the voice navigation tests before changing the pin. Browser content never supplies code to the app or credentials to a request. The desktop application supplies native HTTPS and a bounded reader. It does not include the Argus GUI, media pipeline or script execution.
