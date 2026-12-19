# Crow usage notes

These are observations from editing a JavaScript file, not yet isolated regressions. Reproduce before changing behavior.

Search and line deletion: after searching, the match remained selected. An attempted dd appeared to delete the match rather than the whole line. Check the interaction with selections and the documented dd behavior.

Automatic pairs: while inserting JavaScript methods with braces, extra closing braces remained and had to be removed. Check typed closing-brace skipping and multi-line insertion, including auto-indent.

TypeScript language server: opening the JavaScript file showed an error that a valid TypeScript installation could not be found. Investigate detection and useful recovery guidance; this may be an environment issue rather than a Crow defect.

Whole-file formatting on save is acceptable to the user and is not an issue to remove.
