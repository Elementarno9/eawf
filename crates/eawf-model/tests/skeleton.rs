//! The serde wiring every stored and wire type relies on: a struct that
//! derives `deny_unknown_fields` refuses a record with a key it does not
//! declare.

use serde::Deserialize;

#[derive(Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Record {
    key: String,
}

#[test]
fn skeleton_refuses_unknown_field() {
    let known: Record = serde_json::from_str(r#"{"key": "alpha"}"#).unwrap();
    assert_eq!(
        known,
        Record {
            key: "alpha".to_owned()
        }
    );

    let extra = serde_json::from_str::<Record>(r#"{"key": "alpha", "extra": 1}"#);
    let error = extra.unwrap_err();
    assert!(
        error.is_data(),
        "an unknown key is a data error, got {error:?}"
    );
}
