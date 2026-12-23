---
title: BurnOS Office Roadmap
author: Ada Lovelace
subject: Local Document Tooling
language: en-US
status: draft
tags:
  - office
  - rust
---

# Release Overview

We build **pure-Rust** local tooling with *reviewable* diffs, `offline` safety, and [core contracts](https://example.invalid/office-core).

## Milestones

- [x] Core traits and registry
- [ ] Markdown and DOCX backends
  - Verify untouched round-trip slices

1. Propose reviewable diff
2. Apply after user confirmation

> Keep untouched blocks byte-identical across edits.

```rust
fn check_ready() -> bool {
    true
}
```

## Ownership Matrix

| Area | Owner | Mode |
| --- | :---: | ---: |
| Voice | Ada | Read \| Write |
| Office | İstanbul Core | Draft |

---

<details>
<summary>Preserved raw HTML note</summary>
This block stays verbatim during round-trip edits.
</details>
