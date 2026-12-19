// An iterator flatten and closed serde attributes: the scan reports
// nothing here.

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub struct Batch {
    pub tasks: Vec<Vec<String>>,
}

pub fn keys(batch: &Batch) -> Vec<&String> {
    batch.tasks.iter().flatten().collect()
}
