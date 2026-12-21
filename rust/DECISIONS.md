# Migration decisions

1. **Edition and reach.** Keep one Cargo workspace in the desktop repository. The Rust branch owns both builds. Maintain the original sources in git for comparison.
2. **Implementation.** Rust application, tests, tools, build dependencies and transitive packages. Bind the operating system with Rust. Existing trained weights, audio fixtures and icon files are data. The sole exception is the user's [pinned Mnemosyne service](../docs/v2/MEMORY.md), including its required Python runtime. Use its native Rust module on both targets. Avoid native model runtimes, other languages in BurnOS build scripts, and vendored applications. Review third-party source, licenses and actual imports.
3. **Compatibility.** Match features at the user interaction level. Preserve intentional behavior, natural speech, the orb, command recovery and silence handling. Measure on identical inputs before recommending a change. Use the original Mac and Windows source as primary references. Distinguish synthetic replay, simulated control and physical validation.
4. **Launch.** Keep startup account-free. Leave advanced models, cloud integrations and other panels available on request. A private installer can replace the existing Mac app with a rollback copy while the public release remains unchanged.
5. **Evidence.** Record each result, gap or difference. No silent waivers, fabricated equivalence claims or model-generated approvals.

## Terms

The orb is the shared animated voice surface. A turn is one user request with its valid callbacks. A task is a persisted unit of work with its own generation. A card is a temporary, typed view. Voice activity detection decides which intervals contain speech. Recognition converts them to text. Synthesis converts replies to speech. Endpointing decides when the utterance is complete.
