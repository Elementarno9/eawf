# `entity-title-naming`

Write every entity title as an imperative noun-phrase of at most 72 characters with no trailing period, and put the long-form purpose in the description.

### Rationale

**Entity-title naming.** Every lifecycle and research entity (``Track`` / ``Milestone`` / ``Batch`` / ``Task`` / ``Decision`` / ``Hypothesis`` / ``Incident``) carries a bounded ``title`` and an optional long-form ``description``. The bound exists so titles stay scannable in dense renders — the roadmap tree, plan-view table, and dispatch header all lay titles out in a single fixed-width row, and an unbounded sentence either truncates with an ellipsis (losing the tail) or wraps and breaks the column. A trailing period reads as the end of a sentence, but a title is a label, not prose; the period is visual noise that the description, which IS prose, should carry instead.


### Mechanism

Write ``title`` as an imperative noun-phrase of at most 72 characters with no trailing period — e.g. ``Add bounded title to entities`` or ``Enforce sandbox deny-list at dispatch``, never ``Adds a bounded title to every entity.`` (over-cap once the clause grows, and the period is sentence noise). Put the why / the long-form purpose in ``description`` (bounded at 500 characters); the renderers surface it as a detail block under the bounded title, so the two fields split the label from the explanation rather than competing for one line.


### Verification

eawf enforces the hard bound: it refuses an empty title or one over 72 characters at the boundary where the entity is created. A reviewer checks the style half of the rule: an imperative noun-phrase with no trailing period.
