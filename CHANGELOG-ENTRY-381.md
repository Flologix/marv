### Changed
- **A conversation can be open in one Marv at a time.** `marv -c` in a second terminal used to open the same conversation, and the two overwrote each other's turns. The second one is now told which process has it, and to `/fork` there for a copy.

### Fixed
- **Marv says so when a conversation can't be saved** (a full disk, a folder it can't write to) instead of failing silently.
- **Saving a setting keeps the rest of `config.json`.** Keys this version doesn't know were removed, a crash mid-write could leave a broken file, and a `config.json` that is a link keeps being one.
- `/resume` no longer stops the current conversation's subagents, browser and language servers when it turns out it can't switch.
