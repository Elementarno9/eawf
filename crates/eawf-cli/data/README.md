# Verb data of the eawf command line

`verbs.tsv` holds the 270 command-line verbs of eawf 0.7.4 (family `legacy`, with disposition, replacement and the remediation a usage error prints) and the 149 verbs of eawf 0.1.0 (family `current`, the 90 kept rows and the added rows V1 to V59, with group, section, operation, mutating, payload type and a subset of their arguments and flags). `operations.tsv` holds the 81 operations of the frozen hub contract, the same names as the operation index of eawf-model.

The binary compiles `verbs.tsv` in: the legacy rows are the replacement table of usage errors, and the current rows give each catalogue record of `eawf verbs` its operation, mutating mark and payload type. `tests/catalogue.rs` compares the command tree with both files.

Source: both files are generated from the spec 23 tables (`23-api-contract-tables.md`) and spec 08 (`08-surfaces.md`) of the v0.8.0 plan by `gen_verbs.py` of the planning workspace, which is not part of this repository. Regenerate with `python3 -I gen_verbs.py --specs <plan folder> --out crates/eawf-cli/data`, then check with `python3 -I check_verbs.py --specs <plan folder> --dir crates/eawf-cli/data`. One operator ruling of 2026-12-20 is applied on top of the generated files: the entity reads `entity.show` and `entity.list` join `operations.tsv` (ids R1 and R2), the `show` and `list` verbs the tables marked `local` (milestone, plan, task, decision, action, and `release list`) name them as their operation, and `status` names `daemon.status`. Reapply it after a regeneration; make no other hand edit.

Format: UTF-8, one header row, fields separated by one tab, no quoting; split on the tab, never with a CSV reader.
