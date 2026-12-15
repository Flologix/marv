### Added
- **Marv waits on its Herdr workers instead of sleeping.** The `herdr` tool's new `wait` action returns as soon as a worker you spawned is done or blocked (or any state you ask for), with a timeout, so Marv tells you the moment Claude Code or another worker finishes.

### Fixed
- **Spawning Claude Code in a new folder no longer loses the task.** Claude Code asks whether to trust a folder the first time; the spawn used to fail with "exit status: 1" and drop the task. Now Marv tells you the worker is waiting on you (which pane, what it asks), holds the task you approved, and types it in once you've answered (pressing Enter again if Claude Code, still starting up, swallowed the first), without asking you to approve it again. It never answers the worker's question for you or changes its settings.
