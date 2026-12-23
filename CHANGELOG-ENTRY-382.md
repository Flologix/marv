### Fixed
- **MCP servers over HTTP: text is no longer damaged** when an answer that streams in is cut in the middle of a character. A stream that ends without its answer now fails the call at once instead of hanging until the timeout.
- **An MCP server that writes a lot to stderr without newlines** no longer fills Marv's memory.
- **`marv serve`: a client that reconnects is told when it missed events.** The stream starts with a `reset` event when what it missed is no longer kept, or when the session was resumed since. Event ids now keep growing across a resume, so an old one can't be mistaken for a new one.
