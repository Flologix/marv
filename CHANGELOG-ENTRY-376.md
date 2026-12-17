### Added
- **Pick up a cut-off turn with one key.** When Marv (or the terminal around it) quits mid-turn, the work done so far was already saved; now, after `marv -c` or `/resume`, pressing Enter on the empty prompt continues that turn. The model is told the turn was cut off and checks any call that didn't finish before relying on it.
