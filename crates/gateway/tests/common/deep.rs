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
        // Joined once at the end, so a deep one costs time in its length.
        let open = |level| if self.is_set(level) { "[" } else { r#"{"a":"# };
        let close = |level| if self.is_set(level) { "]" } else { "}" };
        let opening: String = (0..depth).map(open).collect();
        let closing: String = (0..depth).rev().map(close).collect();
        format!("{opening}1{closing}")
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
