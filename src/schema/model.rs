//! The building blocks of a model (see `models`).

pub struct Table {
    pub name: &'static str,
    /// The sequence the `id` default draws from, created before the table
    /// and owned by its `id` column.
    pub id_sequence: Option<&'static str>,
    pub columns: &'static [Column],
    pub primary_key: &'static [&'static str],
    /// CHECK, UNIQUE and FOREIGN KEY constraints, by name.
    pub constraints: &'static [Constraint],
    /// Indexes that are not part of a constraint, by name.
    pub indexes: &'static [Index],
    /// Keep `updated_at` current with the `set_updated_at()` trigger.
    pub updated_at_trigger: bool,
}

pub struct Column {
    pub name: &'static str,
    /// As `format_type` prints it: "text", "timestamp with time zone", "text[]".
    pub ty: &'static str,
    pub not_null: bool,
    /// An SQL expression, e.g. "now()" or "'authorized'".
    pub default: Option<&'static str>,
}

impl Column {
    pub const fn required(name: &'static str, ty: &'static str) -> Self {
        Self {
            name,
            ty,
            not_null: true,
            default: None,
        }
    }

    pub const fn optional(name: &'static str, ty: &'static str) -> Self {
        Self {
            name,
            ty,
            not_null: false,
            default: None,
        }
    }

    pub const fn default(mut self, expression: &'static str) -> Self {
        self.default = Some(expression);
        self
    }
}

pub struct Constraint {
    pub name: &'static str,
    /// What follows `ADD CONSTRAINT <name>`, e.g. "CHECK (...)".
    pub definition: &'static str,
}

impl Constraint {
    pub const fn new(name: &'static str, definition: &'static str) -> Self {
        Self { name, definition }
    }
}

pub struct Index {
    pub name: &'static str,
    /// The whole CREATE INDEX statement.
    pub definition: &'static str,
}

impl Index {
    pub const fn new(name: &'static str, definition: &'static str) -> Self {
        Self { name, definition }
    }
}

pub struct Function {
    /// How COMMENT ON FUNCTION names it, e.g. "make_id(text, bigint)".
    pub signature: &'static str,
    /// A CREATE OR REPLACE FUNCTION statement.
    pub sql: &'static str,
}
