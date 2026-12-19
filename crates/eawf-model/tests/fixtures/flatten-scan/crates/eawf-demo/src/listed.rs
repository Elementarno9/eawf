// flatten listed among other serde arguments: the scan reports this file.

#[derive(serde::Deserialize)]
pub struct Answer {
    pub replayed: bool,
    #[serde(default, flatten)]
    pub extra: std::collections::BTreeMap<String, String>,
}
