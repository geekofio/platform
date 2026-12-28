//! A context written out for the steward.

use std::collections::BTreeMap;
use std::fmt::Write;

use geekofio_audit::ContextValue;

/// One line in which no two contexts read the same:
///
/// - a boolean is `true` or `false`, and a long is its digits, with `-` if negative
/// - a string is quoted: `"3"`
/// - an entity or extension value names its kind around its quoted text:
///   `entity("A::\"root\"")`, `extension("decimal(\"1.0\")")`
/// - a set is `[1, 2]` and a record is `{"name": 1}`, each name quoted like a string
/// - between quotes, `"` and `\` take a `\` before them, and every character that is not
///   printable ASCII is `\u{hex}`, so none can hide, reorder or pass for another
///
/// It recurses, so the context's depth must be bounded.
pub(super) fn render(context: &BTreeMap<String, ContextValue>) -> String {
    let mut out = String::new();
    record(&mut out, context);
    out
}

fn record(out: &mut String, record: &BTreeMap<String, ContextValue>) {
    out.push('{');
    for (index, (name, member)) in record.iter().enumerate() {
        separate(out, index);
        quoted(out, name);
        out.push_str(": ");
        value(out, member);
    }
    out.push('}');
}

fn value(out: &mut String, context_value: &ContextValue) {
    match context_value {
        ContextValue::Bool(value) => out.push_str(if *value { "true" } else { "false" }),
        ContextValue::Long(value) => out.push_str(&value.to_string()),
        ContextValue::String(value) => quoted(out, value),
        ContextValue::Entity(uid) => named(out, "entity", uid),
        ContextValue::Extension(value) => named(out, "extension", value),
        ContextValue::Set(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                separate(out, index);
                value(out, item);
            }
            out.push(']');
        }
        ContextValue::Record(members) => record(out, members),
    }
}

fn separate(out: &mut String, index: usize) {
    if index > 0 {
        out.push_str(", ");
    }
}

fn named(out: &mut String, kind: &str, text: &str) {
    out.push_str(kind);
    out.push('(');
    quoted(out, text);
    out.push(')');
}

fn quoted(out: &mut String, text: &str) {
    out.push('"');
    for character in text.chars() {
        match character {
            '"' | '\\' => out.extend(['\\', character]),
            ' '..='~' => out.push(character),
            // Writing to a `String` cannot fail.
            _ => drop(write!(out, "\\u{{{:x}}}", u32::from(character))),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    fn of(value: ContextValue) -> String {
        render(&[("v".to_owned(), value)].into())
    }

    fn string(text: &str) -> ContextValue {
        ContextValue::String(text.to_owned())
    }

    #[test]
    fn every_kind_reads_as_documented() {
        let context = [
            ("b", ContextValue::Bool(true)),
            ("e", ContextValue::Entity(r#"A::"root""#.to_owned())),
            ("l", ContextValue::Long(-2)),
            ("r", ContextValue::Record([].into())),
            (
                "s",
                ContextValue::Set([string("a b"), ContextValue::Bool(false)].into()),
            ),
            ("x", ContextValue::Extension(r#"ip("::1")"#.to_owned())),
        ]
        .map(|(name, value)| (name.to_owned(), value))
        .into();
        assert_eq!(
            render(&context),
            r#"{"b": true, "e": entity("A::\"root\""), "l": -2, "r": {}, "s": [false, "a b"], "x": extension("ip(\"::1\")")}"#
        );
    }

    #[test]
    fn nothing_but_printable_ascii_comes_out() {
        // Controls, a right-to-left override and isolate, zero-width characters, a combining
        // mark, a filler that shows as blank, a Cyrillic look-alike and a tag character.
        let hostile = "\0\t\n\r\u{1b}\u{7f}\u{85}\u{a0}\u{202e}\u{2067}\u{200b}\u{200d}\u{feff}\
                       \u{301}\u{3164}\u{430}\u{e0041}";
        let escaped = concat!(
            r"\u{0}\u{9}\u{a}\u{d}\u{1b}\u{7f}\u{85}\u{a0}\u{202e}\u{2067}\u{200b}\u{200d}",
            r"\u{feff}\u{301}\u{3164}\u{430}\u{e0041}"
        );
        for value in [
            string(hostile),
            ContextValue::Entity(hostile.to_owned()),
            ContextValue::Extension(hostile.to_owned()),
        ] {
            let shown = of(value);
            assert!(shown.contains(escaped), "{shown}");
            assert!(shown.bytes().all(|b| (b' '..=b'~').contains(&b)), "{shown}");
        }
        let name = render(&[(hostile.to_owned(), string(""))].into());
        assert_eq!(name, format!(r#"{{"{escaped}": ""}}"#));
    }

    #[test]
    fn the_ends_of_printable_ascii_stand_for_themselves() {
        assert_eq!(of(string(" ~")), r#"{"v": " ~"}"#);
        assert_eq!(of(string("\u{1f}")), r#"{"v": "\u{1f}"}"#);
    }

    /// Text that imitates the rendering's own punctuation, escapes and other kinds.
    const ATOMS: [&str; 12] = [
        "",
        "a",
        "1",
        "true",
        r#"""#,
        r"\",
        r"\u{a}",
        "\n",
        r#"a", "b"#,
        r#"a": "b"#,
        r#"entity("a")"#,
        "[]",
    ];

    #[test]
    fn different_trees_render_differently() {
        let mut leaves = vec![
            ContextValue::Bool(true),
            ContextValue::Bool(false),
            ContextValue::Long(1),
            ContextValue::Long(-1),
            ContextValue::Long(11),
            ContextValue::Set([].into()),
            ContextValue::Record([].into()),
        ];
        for atom in ATOMS {
            leaves.push(string(atom));
            leaves.push(ContextValue::Entity(atom.to_owned()));
            leaves.push(ContextValue::Extension(atom.to_owned()));
        }
        let mut trees: BTreeSet<ContextValue> = leaves.iter().cloned().collect();
        for first in &leaves {
            trees.insert(ContextValue::Set([first.clone()].into()));
            for name in ATOMS {
                let member = (name.to_owned(), first.clone());
                trees.insert(ContextValue::Record([member].into()));
            }
            for second in &leaves {
                let pair = [first.clone(), second.clone()];
                trees.insert(ContextValue::Set(pair.clone().into()));
                let inner = ContextValue::Set(pair.into());
                trees.insert(ContextValue::Set([inner].into()));
                let [a, b] = ["a", "b"].map(str::to_owned);
                let members = [(a, first.clone()), (b, second.clone())];
                trees.insert(ContextValue::Record(members.into()));
            }
        }
        let shown: BTreeSet<_> = trees.iter().cloned().map(of).collect();
        assert!(trees.len() > 4000, "{}", trees.len());
        assert_eq!(shown.len(), trees.len());
    }
}
