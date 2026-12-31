//! What a check of the schema finds, one line a difference.

use geekofio_store::schema::{Change, Difference, Inventory};

pub fn shipped() -> Inventory {
    Inventory::expected().unwrap()
}

fn line(difference: &Difference) -> String {
    let Difference {
        kind,
        object,
        change,
    } = difference;
    let change = match change {
        Change::Missing => "missing".to_owned(),
        Change::Unexpected => "unexpected".to_owned(),
        Change::Property {
            property,
            shipped,
            live,
        } => {
            let or_none = |value: &Option<String>| value.clone().unwrap_or("none".to_owned());
            // A source is a hash, which the case cannot foretell.
            if property == "source" {
                "source changed".to_owned()
            } else {
                format!("{property} {} -> {}", or_none(shipped), or_none(live))
            }
        }
    };
    format!("{kind} | {object} | {change}")
}

pub fn lines(differences: &[Difference]) -> Vec<String> {
    differences.iter().map(line).collect()
}
