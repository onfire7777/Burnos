# Local data and controls

A packaged BurnOS 2.0 installation starts with local speech and a local language model. Onboarding needs microphone permission. No account is required. There is no automatic network fallback for the bundled model.

- **Mute** leaves microphone processing active so BurnOS can hear a resume request. **“Turn off the microphone”** closes capture. Click the orb to reopen input. Quitting also closes capture.
- The voice pipeline works on in-memory samples. The app does not save raw microphone audio. Transcripts used as requests can be saved with chat history, job details, explicit memories, notes, terminal output or edits.
- The profile is local JSON. It relies on the account’s filesystem permissions and disk protection. Anyone who can read those files can read the stored content. Avoid dictating credentials, private keys and sensitive text.
- A configured workspace may contain sensitive data. Begin in an empty test folder. Supported processes run with your account’s privileges. Review a command and the project it will run in before approving it. Project build scripts can run arbitrary code.
- Treat a wake word and spoken confirmation as convenience controls. A recording, another person or audio from a nearby device may be heard. Check the target before granting accessibility access.

## Reset or roll back

Quit BurnOS before copying or moving the profile. See [storage](../src/store.rs) for platform paths and overrides. To reset, move the entire BurnOS 2 folder to a private backup, then restart. Workspace files created elsewhere are separate. The desktop rewrite uses its own profile and does not import old credentials or modify the old database. Restoring a previous application build does not undo edits made in other apps.

For private reports use the [security guidance](../SECURITY.md).
