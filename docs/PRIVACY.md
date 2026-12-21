# Local data and controls

A packaged BurnOS 2.0 installation starts with local speech and a local language model. Onboarding needs microphone permission. No account is required. There is no automatic network fallback for the bundled model.

- **Mute** leaves microphone processing active so BurnOS can hear a resume request. **“Turn off the microphone”** closes capture. Click the orb to reopen input. Quitting also closes capture.
- “Show models” reads [local model folders](v2/MODELS.md). Model selection saves a name or tag and a digest in the profile. BurnOS loads the weights directly without starting a model server.
- The voice pipeline works on in-memory samples. The app does not save raw microphone audio. Transcripts used as requests can be saved with chat history, job details, explicit memories, notes, terminal output or edits.
- **Memory is on by default in a packaged build.** Eligible, completed conversations and the words you explicitly ask to save go to a private local Mnemosyne store. The app can use prior statements and source-linked preferences to respond. Say “Only remember what I ask” to stop automatic captures or “Pause memory” to pause long-term reads and writes. Those commands leave local history intact and discard pending automatic saves. While recording is enabled, the app can retry unconfirmed saves for up to one day while the original local chat still exists. An already submitted write may finish. “Forget about” can remove matching local chat entries even if the service has no matching evidence. [See memory controls](v2/MEMORY.md).
- “Show context” checks the current chat. Short context uses up to three turns while the local history normally retains sixteen turns in total. “Extended context” allows up to forty local turns. A return to shorter context keeps the existing archive. “Clear history” clears local chat and task history after confirmation. Explicitly forgotten Mnemosyne records and the associated matching chat turns use a separate confirmation. See [memory controls](v2/MEMORY.md).
- The profile is local JSON and the separate Mnemosyne store uses SQLite. It relies on the account’s filesystem permissions and disk protection. Anyone who can read those files can read the stored content. Avoid dictating credentials, private keys and sensitive text.
- A configured workspace may contain sensitive data. Begin in an empty test folder. Supported processes run with your account’s privileges. Review a command and the project it will run in before approving it. Project build scripts can run arbitrary code.
- Treat a wake word and spoken confirmation as convenience controls. A recording, another person or audio from a nearby device may be heard. Check the target before granting accessibility access.

## Reset or roll back

Quit BurnOS before copying or moving the profile. See [storage](../src/store.rs) for platform paths and overrides. To reset, move the entire BurnOS 2 folder to a private backup, then restart. Workspace files created elsewhere are separate. The desktop rewrite uses its own profile. The optional offline memory importer stages a copy separately. It leaves the old store and credentials alone. Erasure in 2.0 cannot remove the original 0.27 store or independent copies. Keep backups private and consider later erasures before restoring. Restoring a previous application build does not undo edits made in other apps.

For private reports use the [security guidance](../SECURITY.md).
