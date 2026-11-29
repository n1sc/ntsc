//! Types that can cross the boundary of a scoped Rust expression.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RustType {
    Int,
    Float,
    Bool,
    String,
    Bytes,
    Void,
    Session,
}

impl RustType {
    pub fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "int" => Self::Int,
            "float" => Self::Float,
            "bool" => Self::Bool,
            "string" => Self::String,
            "bytes" => Self::Bytes,
            "void" => Self::Void,
            "session" => Self::Session,
            _ => return None,
        })
    }

    pub fn from_member(member: &str) -> Option<Self> {
        Self::parse(member.strip_prefix('!')?.split('/').next()?)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RustInput {
    Value(RustType),
    Object {
        owner: String,
        path: String,
        take: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RustExpression {
    pub dependency: String,
    pub source: String,
    pub inputs: Vec<RustInput>,
    pub output: RustType,
    pub allow_unsafe: bool,
    pub direct_call: bool,
}

impl RustExpression {
    pub fn symbol(&self, index: usize) -> String {
        format!(
            "__ntsc_rust_expr_{}_{}",
            self.dependency.replace('-', "_"),
            index
        )
    }
}
