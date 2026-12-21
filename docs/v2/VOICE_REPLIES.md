# Preventing unrequested readback

A short new utterance could cause a longer, related phrase from an older turn to play as the answer. The recognizer and speaker had different transcripts in this case. Checking only whether the current input equaled the entire output missed it.

- [Local recall](../../src/harness/recall.rs) used to join all short messages to the preceding question. The new query expansion requires a follow-up, and a [second check](../../src/memory/context.rs) compares recalled text to the current utterance alone. A one-word fragment cannot inject an old transcript. Address and response-length preferences still work.
- A past request and an answer copied from it remain in the original archive. [Context selection](../../src/store.rs) omits examples of copying, including truncated copies of a different request. Asking to hear the archive explicitly still works.
- The first [spoken clause](../../src/brain/opening.rs) is screened before synthesis. The complete answer is compared against the current request, earlier input, the supplied background and cited user statements. A copied lead-in followed by a useful answer can be removed. [The matcher](../../src/store/mirror.rs) also catches speaker changes like “my” to “your”. Literal readback, real tool output, dictation and approval phrases have separate paths.
- The old recovery prompt was missing from the decoder's permitted instructions. Three attempts in a clean 17-turn replay returned “Unknown local instruction”. One local retry removes prior assistant answers. A factual question can retain up to three relevant statements as quoted evidence. Other retries use the current request alone. There are no side effects or cloud retries, and the app drops unused references. Failed answers do not teach the next conversation.
- [Qwen’s non-thinking defaults](https://huggingface.co/Qwen/Qwen3-0.6B#best-practices) inform the first local chat decode. The task planner keeps separate decoding settings. This is still a small local model. Fluency does not establish factual accuracy or completion of an action.

The [context regression](../../src/brain/pressure.rs) exposed a second failure. The speaker supplied a workshop name and start time. Seventeen turns into a synthetic local chat, the speaker asked for the name. A valid response quoted part of the statement, so the previous guard treated it as a copy. A retry with no evidence produced an invented name. The guard now recognizes a factual question about that specific statement. It still blocks a matching phrase in response to an unrelated fragment or a replayed command. When screening a direct echo it also compares spoken numbers against digits.

A separate failure could sound like compliance. When asked to pull up an app, chat could reply “Sure! Let me pull Discord up right away.” without opening it. [Intent prediction](INTENT.md) can now hand the original app name to the native launcher. The [speech check](../../src/brain/opening.rs) also screens common unsupported claims of action before early and final speech. It is a language heuristic. Native launch receipts, tool results and the pending review card are authoritative.

## Trying it

1. Say “Testing one two three.” Listen for a microphone acknowledgment.
2. Say “My favorite animal is a blue whale.” Then say “Blue.” An earlier phrase should not come back as the answer.
3. Ask “What did I tell you my favorite animal is?” Expect an attributed answer when the original statement is available.
4. Say “Repeat after me, open Discord.” Expect speech only. Say “Open Discord.” separately to launch the installed application.
5. Try an ordinary question with subtitles on, interrupt playback with a new question and check the second reply. Say “New conversation” for a clean context without deleting history.

The [regression cases](../../src/store/mirror.rs) are synthetic. A short utterance followed by the first ten words of a twelve-word older request reproduces the shape of the field failure. The local decoder test also executes the retry instruction after warming up a real model. No private transcripts or recordings are shipped.
