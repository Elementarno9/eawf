//! The closed set of `projection.read` and `projection.subscribe` routes,
//! each mapped to the module that answers it. No other route exists; a
//! request naming one is refused.

pub mod aggregate;
pub mod entity;
pub mod facts;

/// The module answering a route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Owner {
    /// [`entity`]: a view of one Milestone, Batch, Task, Run or Track, or
    /// of one scope's history, home or search.
    Entity,
    /// [`aggregate`]: a view over many records or over sources outside
    /// the entity index.
    Aggregate,
}

/// Every route with the module answering it, in name order. A route is
/// added by inserting one entry in order.
pub const ROUTES: [(&str, Owner); 25] = [
    ("activity", Owner::Aggregate),
    ("attention", Owner::Aggregate),
    ("batch.detail", Owner::Entity),
    ("config", Owner::Aggregate),
    ("git.pr", Owner::Aggregate),
    ("health", Owner::Aggregate),
    ("health.verdicts", Owner::Aggregate),
    ("history", Owner::Entity),
    ("history.diff", Owner::Entity),
    ("library", Owner::Aggregate),
    ("library.item", Owner::Aggregate),
    ("memory", Owner::Aggregate),
    ("milestone", Owner::Entity),
    ("milestone.acceptance", Owner::Entity),
    ("release", Owner::Aggregate),
    ("repo.list", Owner::Aggregate),
    ("rules", Owner::Aggregate),
    ("run.detail", Owner::Entity),
    ("run.transcript", Owner::Aggregate),
    ("scope.home", Owner::Entity),
    ("search", Owner::Entity),
    ("task.detail", Owner::Entity),
    ("track", Owner::Entity),
    ("workspace", Owner::Aggregate),
    ("worktrees", Owner::Aggregate),
];

#[cfg(test)]
mod tests {
    use super::{Owner, ROUTES};

    #[test]
    fn routes_are_sorted_unique_and_split_ten_entity_fifteen_aggregate() {
        assert!(ROUTES.windows(2).all(|pair| pair[0].0 < pair[1].0));
        let entity = ROUTES
            .iter()
            .filter(|(_, owner)| *owner == Owner::Entity)
            .count();
        assert_eq!((entity, ROUTES.len() - entity), (10, 15));
    }
}
