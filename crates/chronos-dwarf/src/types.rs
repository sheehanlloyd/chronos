//! The type model.
//!
//! DWARF describes C types as a graph of DIEs linked by `DW_AT_type`. This module
//! is the owned, gimli-free representation Chronos resolves that graph into, plus
//! the logic to peel typedefs and cv-qualifiers. Base-type signedness comes from
//! `DW_AT_encoding`, never the type name — on AArch64 plain `char` is unsigned,
//! unlike x86-64, so trusting the name would format characters wrongly.

use std::collections::HashMap;

/// A key identifying a type DIE: its compilation unit index and the DIE's
/// unit-relative offset.
pub type TypeKey = (usize, usize);

/// How a base type's bits are interpreted (`DW_ATE_*`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Encoding {
    /// Signed integer.
    Signed,
    /// Unsigned integer.
    Unsigned,
    /// Boolean.
    Boolean,
    /// Floating point.
    Float,
    /// Signed character.
    SignedChar,
    /// Unsigned character.
    UnsignedChar,
    /// An encoding Chronos does not model specially.
    Other(u16),
}

impl Encoding {
    /// Map a raw `DW_ATE_*` value.
    pub fn from_raw(ate: u16) -> Encoding {
        match ate {
            0x02 => Encoding::Boolean,
            0x04 => Encoding::Float,
            0x05 => Encoding::Signed,
            0x06 => Encoding::SignedChar,
            0x07 => Encoding::Unsigned,
            0x08 => Encoding::UnsignedChar,
            other => Encoding::Other(other),
        }
    }
}

/// A struct/union member.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Member {
    /// Member name.
    pub name: String,
    /// The member's type.
    pub ty: Option<TypeKey>,
    /// Byte offset from the start of the aggregate.
    pub offset: u64,
}

/// An enumerator (name/value pair).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Enumerator {
    /// Enumerator name.
    pub name: String,
    /// Its integer value.
    pub value: i64,
}

/// A resolved type node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Type {
    /// A base type (int, char, double, ...).
    Base {
        /// Type name.
        name: String,
        /// Bit interpretation.
        encoding: Encoding,
        /// Size in bytes.
        size: u64,
    },
    /// A pointer to another type.
    Pointer {
        /// Pointee, or `None` for `void*`.
        target: Option<TypeKey>,
        /// Pointer width in bytes (8 on AArch64).
        size: u64,
    },
    /// A `typedef` alias.
    Typedef {
        /// Alias name.
        name: String,
        /// Aliased type.
        target: Option<TypeKey>,
    },
    /// A `const`-qualified type.
    Const {
        /// Underlying type.
        target: Option<TypeKey>,
    },
    /// A `volatile`-qualified type.
    Volatile {
        /// Underlying type.
        target: Option<TypeKey>,
    },
    /// An array.
    Array {
        /// Element type.
        element: Option<TypeKey>,
        /// Number of elements, if known.
        count: Option<u64>,
    },
    /// A struct.
    Struct {
        /// Struct tag name (may be empty for anonymous).
        name: String,
        /// Size in bytes.
        size: u64,
        /// Members in declaration order.
        members: Vec<Member>,
    },
    /// A union.
    Union {
        /// Union tag name.
        name: String,
        /// Size in bytes.
        size: u64,
        /// Members.
        members: Vec<Member>,
    },
    /// An enum.
    Enum {
        /// Enum tag name.
        name: String,
        /// Size in bytes.
        size: u64,
        /// Enumerators.
        enumerators: Vec<Enumerator>,
    },
    /// The `void` type (an unresolved or absent `DW_AT_type`).
    Void,
}

/// The resolved type table for a module.
#[derive(Default)]
pub struct TypeIndex {
    types: HashMap<TypeKey, Type>,
}

impl TypeIndex {
    /// Insert a resolved type.
    pub fn insert(&mut self, key: TypeKey, ty: Type) {
        self.types.insert(key, ty);
    }

    /// Look up a type by key.
    pub fn get(&self, key: TypeKey) -> Option<&Type> {
        self.types.get(&key)
    }

    /// Number of types recorded.
    pub fn len(&self) -> usize {
        self.types.len()
    }

    /// Whether the index is empty.
    pub fn is_empty(&self) -> bool {
        self.types.is_empty()
    }

    /// Follow typedefs and cv-qualifiers to the underlying type. Returns `None`
    /// only if a link is dangling.
    pub fn strip(&self, key: TypeKey) -> Option<(&Type, TypeKey)> {
        let mut cur = key;
        loop {
            let ty = self.types.get(&cur)?;
            match ty {
                Type::Typedef { target, .. }
                | Type::Const { target }
                | Type::Volatile { target } => match target {
                    Some(next) => cur = *next,
                    None => return Some((ty, cur)),
                },
                _ => return Some((ty, cur)),
            }
        }
    }

    /// The byte size of a type (following typedefs/qualifiers), if determinable.
    pub fn size_of(&self, key: TypeKey) -> Option<u64> {
        let (ty, k) = self.strip(key)?;
        match ty {
            Type::Base { size, .. }
            | Type::Pointer { size, .. }
            | Type::Struct { size, .. }
            | Type::Union { size, .. }
            | Type::Enum { size, .. } => Some(*size),
            Type::Array { element, count } => {
                let elem = (*element)?;
                let es = self.size_of(elem)?;
                Some(es * count.unwrap_or(0))
            }
            Type::Void => None,
            _ => {
                let _ = k;
                None
            }
        }
    }

    /// A C-like name for a type, for display (e.g. `struct payload *`, `int[16]`).
    pub fn name_of(&self, key: TypeKey) -> String {
        match self.types.get(&key) {
            None => "?".to_string(),
            Some(Type::Base { name, .. }) => name.clone(),
            Some(Type::Typedef { name, .. }) => name.clone(),
            Some(Type::Void) => "void".to_string(),
            Some(Type::Pointer { target, .. }) => match target {
                Some(t) => format!("{} *", self.name_of(*t)),
                None => "void *".to_string(),
            },
            Some(Type::Const { target }) => match target {
                Some(t) => format!("const {}", self.name_of(*t)),
                None => "const void".to_string(),
            },
            Some(Type::Volatile { target }) => match target {
                Some(t) => format!("volatile {}", self.name_of(*t)),
                None => "volatile void".to_string(),
            },
            Some(Type::Array { element, count }) => {
                let e = element
                    .map(|t| self.name_of(t))
                    .unwrap_or_else(|| "?".into());
                match count {
                    Some(n) => format!("{e}[{n}]"),
                    None => format!("{e}[]"),
                }
            }
            Some(Type::Struct { name, .. }) => {
                if name.is_empty() {
                    "struct <anon>".into()
                } else {
                    format!("struct {name}")
                }
            }
            Some(Type::Union { name, .. }) => format!("union {name}"),
            Some(Type::Enum { name, .. }) => format!("enum {name}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encoding_mapping() {
        assert_eq!(Encoding::from_raw(0x05), Encoding::Signed);
        assert_eq!(Encoding::from_raw(0x08), Encoding::UnsignedChar);
        assert_eq!(Encoding::from_raw(0x04), Encoding::Float);
        assert_eq!(Encoding::from_raw(0x99), Encoding::Other(0x99));
    }

    #[test]
    fn strip_and_size_through_typedef_and_const() {
        let mut idx = TypeIndex::default();
        let int: TypeKey = (0, 1);
        let cint: TypeKey = (0, 2);
        let td: TypeKey = (0, 3);
        idx.insert(
            int,
            Type::Base {
                name: "int".into(),
                encoding: Encoding::Signed,
                size: 4,
            },
        );
        idx.insert(cint, Type::Const { target: Some(int) });
        idx.insert(
            td,
            Type::Typedef {
                name: "myint".into(),
                target: Some(cint),
            },
        );
        let (stripped, _) = idx.strip(td).unwrap();
        assert!(matches!(stripped, Type::Base { size: 4, .. }));
        assert_eq!(idx.size_of(td), Some(4));
        assert_eq!(idx.name_of(td), "myint");
    }
}
