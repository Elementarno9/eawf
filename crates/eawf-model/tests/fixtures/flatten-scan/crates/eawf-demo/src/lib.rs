// A request that flattens a shared field group: the scan reports this file.

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub idempotency_key: String,
    #[serde(flatten)]
    pub target: Target,
}

#[derive(serde::Deserialize)]
pub struct Target {
    pub key: String,
}
