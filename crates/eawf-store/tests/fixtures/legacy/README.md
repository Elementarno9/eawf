# eawf 0.7.4 fixture trees

Four scrubbed eawf 0.7.4 project trees for the importer tests, each packed as `.tar.gz` and holding `.gitignore` and `.ea/` only (no `.git`). Tests unpack an archive into a temporary folder and edit only that copy; nothing in this folder is ever written.

Each tree was seeded with the installed eawf 0.7.4 from a parity fixture recipe, cut down to what the importer reads, scrubbed of personal data and read back with 0.7.4 (status, Milestone, Task, Decision, release and action lists all exited 0 and changed no file).

| Archive | sha256 | Source recipe | Generation |
| --- | --- | --- | --- |
| `F2.tar.gz` | `860a3328941686b7f3a82f0a481fe967e30e251d75109b68def889abe78fc48c` | F2, lifecycle tree, run whole | `gen-5b0ad9062b04c597` |
| `F4.tar.gz` | `6991f03aede3f5a0b21fdf6e9d9b87ec79cfb71f585e96db693edd242851cd3f` | F4, inbox tree, without its operator acts | `gen-adce8c75de2133c9` |
| `F5.tar.gz` | `30d79a37f57d7b2859f9619500c7d42f44515a419e4ef29c4ae1cade1530a4ca` | F5, release tree: the eawf repository's `.ea/` with a shape-covering subset of its generation | `gen-ca819f3245bf71a8` |
| `F5-phases.tar.gz` | `6928d4c157913b39289e86fbfce7448f82f5d8e5efecedb1d04e0ba0a9517306` | the same seeded F5 tree with the COMPLETED legacy phases `P00` and `P36` added | `gen-ca819f3245bf71a8` |

## Facts the tests assert

- Every tree resolves its generation from the marker and `selected.json`: the marker's generation id equals the selection's, and the id is `gen-` followed by the first 16 hex digits of the selected manifest digest.
- Every source the reader reads parses with no refused row, and the rows read per file equal the file's line count. Line counts per file, with `<gen>` the generation folder:

| File under `.ea/` | F2 | F4 | F5 | F5-phases |
| --- | --- | --- | --- | --- |
| `generations/<gen>/history/change.jsonl` | 35 | 9 | 120 | 120 |
| `generations/<gen>/ledger/actual.jsonl` | - | - | 13 | 13 |
| `generations/<gen>/ledger/artifact.jsonl` | - | - | 8 | 8 |
| `generations/<gen>/ledger/audit.jsonl` | - | - | 5 | 5 |
| `generations/<gen>/ledger/batch.jsonl` | 1 | - | 22 | 22 |
| `generations/<gen>/ledger/campaign_finding.jsonl` | - | - | 42 | 42 |
| `generations/<gen>/ledger/decision.jsonl` | - | 1 | 59 | 59 |
| `generations/<gen>/ledger/estimate.jsonl` | - | - | 4 | 4 |
| `generations/<gen>/ledger/evidence.jsonl` | - | 1 | 8 | 8 |
| `generations/<gen>/ledger/incident.jsonl` | - | - | 21 | 21 |
| `generations/<gen>/ledger/legacy.jsonl` | - | - | 4 | 4 |
| `generations/<gen>/ledger/memory.jsonl` | - | - | 53 | 53 |
| `generations/<gen>/ledger/milestone.jsonl` | 2 | - | 15 | 17 |
| `generations/<gen>/ledger/receipt.jsonl` | - | - | 39 | 39 |
| `generations/<gen>/ledger/run.jsonl` (counted only) | - | - | 712 | 712 |
| `generations/<gen>/ledger/snapshots/task.<sha256>.jsonl` | - | - | 52 | 52 |
| `generations/<gen>/ledger/task.jsonl` | 3 | - | 53 | 53 |
| `generations/<gen>/local/history/change.jsonl` | 11 | 4 | - | - |
| `generations/<gen>/local/ledger/run.jsonl` (counted only) | 8 | 2 | - | - |
| `store/event.jsonl` (counted only) | 51 | 18 | - | - |
| `store/conformance_stage.jsonl` | - | - | 84 | 84 |
| `store/release.jsonl` | - | - | 43 | 43 |
| `store/release_checkpoint_receipt.jsonl` | - | - | 250 | 250 |
| `store/release_record.jsonl` | - | - | 87 | 87 |
| `store/release_train_advance.jsonl` | - | - | 3 | 3 |

- F5's live Task ledger holds all 19 Task row shapes; its Decision ledger holds 21 rows of row status `imported`, which read through the legacy arm with their carried status (`active` or `superseded`) in the nested payload.
- The legacy phases (`P21` in F5; `P00`, `P21` and `P36` in F5-phases) read as Milestone rows of the legacy shape, without an `MLS-` key.
- The generation document of F5 holds 4 enveloped and 6 bare Task rows (3 of them with a title) and an enveloped project row; F2 holds 4 bare Task rows and F4 one. Project code and name: `PRFB`/`PRFB`, `PRFD`/`PRFD`, `EAWF`/`Eä Workflow`.
- F5's checkpoint receipts name 26 distinct gates, read as plain strings.

## What the trees lack, and how tests supply it

- No tree has `.ea/store/rewrite_map.jsonl`: a test writes pairs into an unpacked copy.
- Every tree is consistent: a test edits an unpacked copy to make the marker name another generation or to change the selected digest.
- F5 has no local tier: tests use F2 or F4 for `local/`.
- `.ea/local/release-pipeline/0.7.4/journal.jsonl` in F5 is not an importer source and is not read.
- No tree holds the row shapes other 0.7.4 repositories wrote: a PlanRevision without `provider_tuple`, calibration rows with a null `task_ref` or a `nulled_fields` list, an artifact without `sha256` or `size_bytes`, an audit without `report_artifact_id`, a PLANNED Batch without `target_branch`, a carried-over project row without `track_ids`, `track_outcome` rows, an enveloped Task with a `continuation`, a generation document without a project row, and a Decision title over 72 characters. Tests write each, with invented values, into an unpacked copy.
