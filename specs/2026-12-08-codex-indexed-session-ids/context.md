# Acceptance context

An ordinary SQLite read-only connection created both WAL and SHM sidecars when pointed at a closed WAL-mode fixture. Immutable mode avoids these writes. Candidate IDs therefore come from the last checkpoint, while the strict project/source operation consults current provider state.

The full Codex listing preserves independent legacy carriers, whereas the original by-ID command first tries SQLite's selected path. Initial workstation tests with a strict full-metadata prototype showed that parsing the selected file after appends could add over a second and lengthen the window for a second full listing. The project/source check reads the selected header and validates listing admission and uniqueness. It repeats the proof once when the file set stays stable and the observed changes are growth of plain files.

The isolated fixtures cover both transports, a checkpoint versus a WAL-only insert, an empty or missing index, canonical ordering, malformed and duplicate IDs, a 2 MiB ID, the 32,768/32,769 boundary, old paginated pages, and a legacy duplicate whose filename points to another UUID. Publication tests exercise appends to the selected and unrelated files, an introduced duplicate, a header rewrite with increasing file size, and SQLite switching carriers. The corrupt-cache fixture puts the selected and ancestor counts beyond the ordinary listing's aggregate limit. Cache-proof exhaustion falls back until the normal listing supplies current fingerprints.

The configured 1.38.0 release binary returned 533 distinct canonical candidates from the workstation checkpoint, including the active and quiet sessions selected for measurement. It returned a verified six-field project source for each session. The active projection succeeded over both standard output and a fresh output file. The isolated run passed 1,218 library and 10 integration tests, including the corrupt-cache and concurrent-growth regressions.

The [Companion repository performance investigation](../../../../My%20Tools/My%20Commit%20Message%20Generator/docs/investigations/companion-workflow-performance-repositories.md) owns the server and device results.
