//! Values nested to a chosen depth, in each shape, with schemas that type them.

#![allow(dead_code)]

#[derive(Debug, Clone, Copy)]
pub enum Shape {
    Sets,
    Records,
    Mixed,
}

pub const SHAPES: [Shape; 3] = [Shape::Sets, Shape::Records, Shape::Mixed];

impl Shape {
    fn is_set(self, level: usize) -> bool {
        match self {
            Self::Sets => true,
            Self::Records => false,
            Self::Mixed => level.is_multiple_of(2),
        }
    }

    /// JSON for `depth` sets and records around a number.
    pub fn json(self, depth: usize) -> String {
        (0..depth)
            .rev()
            .fold("1".to_owned(), |inner, level| match self.is_set(level) {
                true => format!("[{inner}]"),
                false => format!(r#"{{"a":{inner}}}"#),
            })
    }

    /// The schema type of `json(depth)`, with every record attribute required.
    pub fn ty(self, depth: usize) -> String {
        self.typed(depth, "a")
    }

    /// The same with every record attribute optional, which an entity needs when deep.
    pub fn optional_ty(self, depth: usize) -> String {
        self.typed(depth, "a?")
    }

    fn typed(self, depth: usize, field: &str) -> String {
        (0..depth)
            .rev()
            .fold("Long".to_owned(), |inner, level| match self.is_set(level) {
                true => format!("Set<{inner}>"),
                false => format!("{{ {field}: {inner} }}"),
            })
    }
}
