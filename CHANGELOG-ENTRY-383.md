### Fixed
- **Tools installed with mise work in the sandbox when only mise's shims are on your `PATH`.** The sandbox hides `~/.config/mise`, so a shim failed ("No version is set for shim: node") or the system's version ran instead of yours, and the model spent calls exporting `PATH`. Marv now puts the tools' own folders on the sandbox's `PATH`.
