### Changed

- **Questions get answered, not researched forever.** Asked to "check my config", a model could run 30 commands and never reply. Marv now tells the model to answer a question or a review as soon as the main evidence is in, then offer to dig deeper. And after 12 tool calls without a word to you, in a turn that changed no files, Marv adds a one-time note telling the model to answer now if it can, or say in one line what's still missing. `"answerCheckpoint"` in the config changes the 12; `0` turns the note off.
