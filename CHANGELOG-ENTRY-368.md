### Fixed
- **Updating Marv while a session is open no longer breaks `process` and `browser`.** After `npm install -g` replaced Marv's binary, every background process and browser call in the open session failed with "Can't find source path … (deleted)". Marv now uses a private copy of the binary it is running.
