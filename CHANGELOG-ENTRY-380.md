### Fixed
- **Compaction no longer loses the start of its summary** when the connection drops while it's being written. The summary replaces the conversation, so what was lost was gone.
- **Messages from other agents survive Esc.** Stopping a turn while its checks ran threw away the messages it had just read; they now wait for the next turn.
- **Anthropic: a dropped connection no longer loses a tool call** the model had already finished asking for, and a reply that filled the context window counts as cut off instead of finished.
- **Stopping during parallel tool calls keeps the results of those that had finished** instead of telling the model they were interrupted.
