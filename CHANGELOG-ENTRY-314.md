### Added

- **Edit Jupyter notebooks cell by cell (#314).** The new `notebook_edit` tool replaces, inserts or deletes one cell of a `.ipynb`, named by the number or id `read_file` shows (`--- cell 3 (code, id 4f2a9c1e) ---`). Replacing a code cell clears its outputs. The rest of the file stays exactly as it was (indent, key order, nbformat version), and the change asks, is checked for protected paths and stale reads, and is undone by `/undo` just like `edit_file`. It doesn't run cells. `read_file` now shows each cell's id and cuts a cell's outputs at 4,000 characters.
