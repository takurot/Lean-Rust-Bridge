//! Shared ASCII identifier, Rust keyword, and Lean 4 reserved-word checks.

/// Rust 2021 / 2024 keywords rejected as user identifiers.
pub const RUST_KEYWORDS: &[&str] = &[
    "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum", "extern",
    "false", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub",
    "ref", "return", "self", "Self", "static", "struct", "super", "trait", "true", "type",
    "unsafe", "use", "where", "while", "abstract", "become", "box", "do", "final", "macro",
    "override", "priv", "try", "typeof", "unsized", "virtual", "yield", "gen",
];

/// Lean 4 keywords and parser-reserved tokens rejected in generated identifiers.
pub const LEAN_RESERVED: &[&str] = &[
    "abbrev",
    "attribute",
    "axiom",
    "builtin_initialize",
    "by",
    "calc",
    "class",
    "coinductive",
    "declare_syntax_cat",
    "decreasing_by",
    "def",
    "deriving",
    "do",
    "elab",
    "else",
    "end",
    "example",
    "export",
    "extends",
    "false",
    "for",
    "from",
    "fun",
    "have",
    "if",
    "import",
    "in",
    "inductive",
    "infix",
    "infixl",
    "infixr",
    "initialize",
    "instance",
    "lemma",
    "let",
    "local",
    "macro",
    "match",
    "meta",
    "mut",
    "mutual",
    "namespace",
    "nofun",
    "nomatch",
    "noncomputable",
    "nonrec",
    "notation",
    "opaque",
    "open",
    "partial",
    "postfix",
    "prefix",
    "private",
    "Prop",
    "protected",
    "public",
    "register_simp_attr",
    "return",
    "scoped",
    "section",
    "set_option",
    "show",
    "sorry",
    "Sort",
    "structure",
    "syntax",
    "termination_by",
    "theorem",
    "then",
    "true",
    "type",
    "Type",
    "universe",
    "unsafe",
    "variable",
    "where",
    "with",
    "_root_",
];

/// Lean core, `namespace Spec`, and generated-module identifiers that user model names must not shadow.
pub const LEAN_GENERATED_TYPE_COLLISIONS: &[&str] = &[
    "Step",
    "Bool",
    "UInt8",
    "UInt16",
    "UInt32",
    "UInt64",
    "Except",
    "Nat",
    "Int",
    "String",
    "Option",
    "List",
    "Array",
    "Unit",
    "Result",
    "Repr",
    "DecidableEq",
    "InitGoal",
    "StepGoal",
    "initial",
    "inv",
    "post",
    "validResult",
    "init_ok",
    "step_ok",
];

/// Lean 4 auto-generated `structure` declarations that struct fields must not collide with.
pub const LEAN_STRUCT_FIELD_COLLISIONS: &[&str] = &[
    "mk",
    "rec",
    "recOn",
    "casesOn",
    "noConfusion",
    "noConfusionType",
    "ctorIdx",
    "toCtorIdx",
    "below",
    "brecOn",
    "_sizeOf_1",
    "_sizeOf_inst",
];

/// Lean 4 auto-generated `inductive` declarations that enum variants must not collide with.
pub const LEAN_ENUM_VARIANT_COLLISIONS: &[&str] = &[
    "rec",
    "recOn",
    "casesOn",
    "noConfusion",
    "noConfusionType",
    "ctorIdx",
    "toCtorIdx",
    "below",
    "brecOn",
    "ctorElim",
    "ctorElimType",
    "ofNat",
    "ofNat_ctorIdx",
    "_sizeOf_1",
    "_sizeOf_inst",
];

/// Returns `true` if `raw` is a Rust raw identifier (`r#...`).
pub fn is_raw_ident(raw: &str) -> bool {
    raw.starts_with("r#")
}

/// Returns `true` if `s` is a non-empty ASCII identifier (`[A-Za-z_][A-Za-z0-9_]*`), excluding `"_"`.
pub fn is_ascii_ident_syntax(s: &str) -> bool {
    let Some(&first) = s.as_bytes().first() else {
        return false;
    };
    if s == "_" || !(first.is_ascii_alphabetic() || first == b'_') {
        return false;
    }
    s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

pub fn is_rust_keyword(s: &str) -> bool {
    RUST_KEYWORDS.contains(&s)
}

pub fn is_lean_reserved(s: &str) -> bool {
    LEAN_RESERVED.contains(&s)
}

pub fn is_lean_generated_type_collision(s: &str) -> bool {
    LEAN_GENERATED_TYPE_COLLISIONS.contains(&s)
}

pub fn is_lean_struct_field_collision(s: &str) -> bool {
    LEAN_STRUCT_FIELD_COLLISIONS.contains(&s)
}

pub fn is_lean_enum_variant_collision(s: &str) -> bool {
    LEAN_ENUM_VARIANT_COLLISIONS.contains(&s)
}

pub fn is_rust_ident(s: &str) -> bool {
    is_ascii_ident_syntax(s) && !is_rust_keyword(s)
}

pub fn is_rust_lean_ident(s: &str) -> bool {
    is_ascii_ident_syntax(s) && !is_rust_keyword(s) && !is_lean_reserved(s)
}

/// Returns `true` if `id` is a valid ASCII target identifier starting with an ASCII letter.
pub fn is_valid_target_id_ident(id: &str) -> bool {
    id.as_bytes()
        .first()
        .is_some_and(|b| b.is_ascii_alphabetic())
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && !is_rust_keyword(id)
        && !is_lean_reserved(id)
}

/// Returns `true` if `id` collides case-insensitively with reserved generated Lean module names.
pub fn is_reserved_generated_module_name(id: &str) -> bool {
    matches!(
        id.to_ascii_lowercase().as_str(),
        "goals" | "audit" | "oracle"
    )
}

/// Returns `true` if `module` is a non-empty `::`-separated sequence of valid ASCII Rust identifiers.
pub fn is_valid_module_path(module: &str) -> bool {
    !module.is_empty()
        && !module.starts_with("::")
        && !module.ends_with("::")
        && module.split("::").all(is_rust_ident)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_ascii_rust_and_lean_identifiers() {
        assert!(is_rust_lean_ident("State"));
        assert!(is_rust_lean_ident("count_1"));
        assert!(!is_rust_lean_ident("_"));
        assert!(!is_rust_lean_ident("1bad"));
        assert!(!is_rust_lean_ident("状態"));
        assert!(!is_rust_lean_ident("match"));
        assert!(!is_rust_lean_ident("have"));
        assert!(!is_rust_lean_ident("Type"));
        assert!(!is_rust_lean_ident("_root_"));
        assert!(is_raw_ident("r#type"));
        assert!(!is_raw_ident("State"));
        assert!(is_lean_generated_type_collision("Step"));
        assert!(is_lean_generated_type_collision("UInt64"));
        assert!(is_lean_generated_type_collision("validResult"));
        assert!(is_lean_generated_type_collision("init_ok"));
        assert!(is_lean_generated_type_collision("Repr"));
        assert!(!is_lean_generated_type_collision("State"));
        assert!(is_lean_struct_field_collision("mk"));
        assert!(is_lean_struct_field_collision("_sizeOf_1"));
        assert!(is_lean_enum_variant_collision("ofNat"));
        assert!(is_lean_enum_variant_collision("rec"));
        assert!(!is_lean_enum_variant_collision("Inc"));
        assert!(is_valid_target_id_ident("Counter"));
        assert!(!is_valid_target_id_ident("1Bad"));
        assert!(is_reserved_generated_module_name("Goals"));
        assert!(is_valid_module_path("foo::bar"));
        assert!(!is_valid_module_path("crate::foo"));
    }
}
