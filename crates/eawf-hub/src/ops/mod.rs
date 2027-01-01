//! The operation dispatch. Each ops module lists the methods it serves in
//! its own `METHODS` table and [`TABLES`] joins those tables, so an
//! operation is added by appending one entry to its module's table, and a
//! new ops module by appending its table to [`TABLES`].

pub mod certify;
pub mod config;
pub mod daemon;
pub mod dispatch;
pub mod domain;
pub(crate) mod effect;
pub mod hub;
pub mod plan;
pub mod plan_apply;
pub mod question;
pub mod read;
pub mod release;
pub mod repo;
pub mod scheduler;
pub mod stalls;
pub mod store;
pub mod subscribe;
pub mod usage;
pub mod workspace;

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

use crate::jsonrpc::RpcError;
use crate::server::Hub;

/// What a handler answers: the operation's result as JSON, or the error.
pub type Reply = Pin<Box<dyn Future<Output = Result<Value, RpcError>> + Send>>;

/// The function serving one operation.
pub type Handler = fn(Call) -> Reply;

/// One call of an operation, as a handler receives it.
#[derive(Debug)]
pub struct Call {
    /// The hub serving the call.
    pub hub: Arc<Hub>,
    /// The request's parameters; `null` when the request carried none.
    pub params: Value,
}

/// One entry of a module's `METHODS` table.
#[derive(Debug, Clone, Copy)]
pub struct Method {
    /// The operation name, one of the frozen operation index.
    pub name: &'static str,
    /// The function serving it.
    pub handler: Handler,
}

/// The `METHODS` table of every ops module, in module name order.
pub const TABLES: [&[Method]; 17] = [
    certify::METHODS,
    config::METHODS,
    daemon::METHODS,
    dispatch::METHODS,
    domain::METHODS,
    hub::METHODS,
    plan::METHODS,
    question::METHODS,
    read::METHODS,
    release::METHODS,
    repo::METHODS,
    scheduler::METHODS,
    stalls::METHODS,
    store::METHODS,
    subscribe::METHODS,
    usage::METHODS,
    workspace::METHODS,
];

/// The handlers of a hub, looked up by operation name.
#[derive(Debug, Clone)]
pub struct Dispatch {
    handlers: BTreeMap<&'static str, Handler>,
}

impl Dispatch {
    /// Builds the dispatch of every method in `tables`; [`TABLES`] for the
    /// hub that serves the frozen operations.
    #[must_use]
    pub fn new(tables: &[&[Method]]) -> Self {
        let handlers = tables
            .iter()
            .flat_map(|table| table.iter())
            .map(|method| (method.name, method.handler))
            .collect();
        Self { handlers }
    }

    /// Runs the handler of `method`, unless the call is a mutation from a
    /// shadow import, which is refused before any handler is looked up.
    ///
    /// # Errors
    ///
    /// Returns [`RpcError::MethodNotFound`] for a name no table lists, and
    /// otherwise whatever error the shadow check or the handler answers.
    pub async fn call(&self, method: &str, call: Call) -> Result<Value, RpcError> {
        if let Some(refused) = crate::shadow::refuse_mutation(method, &call).await? {
            return Ok(refused);
        }
        let handler = self
            .handlers
            .get(method)
            .ok_or_else(|| RpcError::MethodNotFound(method.to_owned()))?;
        handler(call).await
    }
}

/// Reads a request's parameters as the operation's request type; absent
/// parameters read as an empty object, so a request type with no required
/// field accepts a request without `params`.
///
/// # Errors
///
/// Returns [`RpcError::InvalidParams`] with the parser's message when the
/// parameters fail the type.
pub fn params<T: DeserializeOwned>(params: Value) -> Result<T, RpcError> {
    decode(params).map_err(RpcError::InvalidParams)
}

/// Reads a request's parameters as [`params`] does, for the projection and
/// question reads, which keep 0.7.4's code for parameters that fail the
/// type.
///
/// # Errors
///
/// Returns [`RpcError::ValidationFailed`] with the parser's message when
/// the parameters fail the type.
pub fn validated<T: DeserializeOwned>(params: Value) -> Result<T, RpcError> {
    decode(params).map_err(RpcError::ValidationFailed)
}

/// Reads `params` as `T`, absent parameters as an empty object; the error
/// is the parser's message.
fn decode<T: DeserializeOwned>(params: Value) -> Result<T, String> {
    let params = if params.is_null() {
        Value::Object(Map::new())
    } else {
        params
    };
    serde_json::from_value(params).map_err(|error| error.to_string())
}

/// Renders an operation's typed result as JSON.
///
/// # Errors
///
/// Returns [`RpcError::Internal`] when the result cannot be rendered,
/// which only a map with keys that are not strings causes.
pub fn result<T: Serialize>(value: &T) -> Result<Value, RpcError> {
    serde_json::to_value(value).map_err(|error| RpcError::Internal(error.to_string()))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use eawf_model::operations::OPERATIONS;

    use super::{Dispatch, TABLES};

    #[test]
    fn tables_name_each_frozen_operation_at_most_once() {
        let frozen: BTreeSet<&str> = OPERATIONS.iter().map(|operation| operation.name).collect();
        let mut seen = BTreeSet::new();
        for method in TABLES.iter().flat_map(|table| table.iter()) {
            assert!(
                frozen.contains(method.name),
                "{} is not frozen",
                method.name
            );
            assert!(seen.insert(method.name), "{} is served twice", method.name);
        }
        assert!(seen.contains("daemon.ping"));
    }

    /// A frozen operation no table lists has no handler, so the dispatch
    /// answers it method-not-found: the hub's refusal of an operation not
    /// built yet.
    #[test]
    fn each_frozen_operation_has_one_handler_or_the_not_built_refusal() {
        let dispatch = Dispatch::new(&TABLES);
        for operation in &OPERATIONS {
            let tables = TABLES
                .iter()
                .filter(|table| table.iter().any(|method| method.name == operation.name))
                .count();
            assert!(tables <= 1, "{} is in {tables} tables", operation.name);
            assert_eq!(
                dispatch.handlers.contains_key(operation.name),
                tables == 1,
                "{}",
                operation.name
            );
        }
        let listed = TABLES.iter().map(|table| table.len()).sum::<usize>();
        assert_eq!(dispatch.handlers.len(), listed);
    }
}
