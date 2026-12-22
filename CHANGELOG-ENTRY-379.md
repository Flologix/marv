### Fixed
- **A tool that crashes no longer takes the turn down.** `glob` on a symlinked folder or a submodule crashed and ended the whole run. It now lists what's inside, and any tool that crashes is a failed call the model can work around.
- **`read_file` can't flood the conversation.** One read of a wide file (a CSV, a JSONL log) could return 250k tokens; a page now ends at 60,000 characters and says where to go on. Files over 100 MB are refused with a pointer to bash instead of being loaded whole.
- **The end of a very long command output is kept.** Past 2 MB, bash dropped everything after, including a test run's summary. It now keeps the start and the end.
- **`grep` says when it skipped a file for its size** (over 1 MB) instead of just "No matches.", and searches such a file when it's named.
- **Browser screenshots no longer fail with "File exists"** after the browser was reopened in a session.
