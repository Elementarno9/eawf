# `commit-prefix`

A Batch commit is ``<type>: <summary>`` with one ``Batch:`` trailer and a ``Task:`` trailer per Task it delivers; state is committed once per pull request as one ``state: seal`` commit.

### Commit prefix

A commit names the Batch and the Tasks it delivers in body trailers, under decision D101, which superseded D94. Conventional-commit types, in every form below: ``feat``, ``fix``, ``chore``, ``docs``, ``refactor``, ``test``, ``build``, ``perf``, ``ci``, ``revert``, ``state``.

- **Batch commit** — ``<type>: <summary>`` with no bracket prefix, exactly one ``Batch: BAT-<NNNN>`` trailer and one ``Task: <KEY>`` trailer for every Task it delivers, each a Task of that Batch. A commit delivering a single Task may carry its ``Task:`` trailer alone. Review refuses a commit naming no Task, several Tasks without a ``Batch`` trailer, a Task twice, two ``Batch`` trailers, or a Task of another Batch.
- **Seal commit** — ``state: seal``, written once per pull request when it opens, touching only committed state paths. Review fixes are code-only commits; the acceptance record and the release record are the only later ``state:`` commits.

Write no bracketed subject prefix and no older scope trailer: every commit carries the native trailers above.

Body: a few lines on why. Trailers: the ``Task`` trailer, an optional ``Batch`` trailer, and a recognized Claude or Codex ``Co-Authored-By`` trailer.
