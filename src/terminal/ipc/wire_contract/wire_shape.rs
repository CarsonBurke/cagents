//! The postcard shape of a type graph, as `tests/fixtures/wire-formats` records
//! it for each protocol.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[cfg(test)]
mod trace;

/// The shape of one value position.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub(super) enum Shape {
    /// Never reached by tracing.
    #[default]
    Unknown,
    /// A field its reader asks nothing for, so that it takes no bytes: one that
    /// came later than the protocol it reads.
    Nothing,
    Unit,
    Bool,
    I8,
    I16,
    I32,
    I64,
    I128,
    U8,
    U16,
    U32,
    U64,
    U128,
    F32,
    F64,
    Char,
    Str,
    Bytes,
    Option(Box<Shape>),
    Seq(Box<Shape>),
    Map(Box<Shape>, Box<Shape>),
    Tuple(Vec<Shape>),
    /// A struct or enum, by its key in [`Shapes::containers`].
    Container(String),
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) enum Container {
    UnitStruct,
    Newtype(Shape),
    TupleStruct(Vec<Shape>),
    Struct(Vec<(String, Shape)>),
    /// Variants by postcard index; `None` until a pass visits it.
    Enum(Vec<(String, Option<Fields>)>),
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) enum Fields {
    Unit,
    Newtype(Shape),
    Tuple(Vec<Shape>),
    Struct(Vec<(String, Shape)>),
}

/// The traced shapes of a protocol's client and server envelopes.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Shapes {
    pub(super) client: Shape,
    pub(super) server: Shape,
    pub(super) containers: BTreeMap<String, Container>,
}
