mod support;

use std::collections::BTreeMap;
use support::core_shape::{added, core_shape};

fn shape(source: &str) -> BTreeMap<String, usize> {
    core_shape(source).unwrap_or_else(|error| panic!("cannot parse {source:?}: {error}"))
}

fn sorted(mut keys: Vec<String>) -> Vec<String> {
    keys.sort();
    keys
}

const COUNTED: &[(&str, &str, &[&str])] = &[
    (
        "enum variant",
        "enum Kind { Toil, Checks }",
        &["enum variant Kind::Checks", "enum variant Kind::Toil"],
    ),
    ("pub const", "pub const TOIL: &str = \"toil\";", &["const TOIL"]),
    ("private const", "const TOIL: &str = \"toil\";", &["const TOIL"]),
    ("pub(crate) const", "pub(crate) const TOIL: &str = \"toil\";", &["const TOIL"]),
    ("static", "static NAMES: [&str; 1] = [\"toil\"];", &["static NAMES"]),
    (
        "impl const",
        "impl Kind { pub const TOIL: &'static str = \"toil\"; }",
        &["const TOIL"],
    ),
    ("trait const", "trait Named { const NAME: &'static str; }", &["const NAME"]),
    (
        "== against a literal",
        "fn route(name: &str) -> bool { name == \"toil\" }",
        &["name comparison in fn route against \"toil\""],
    ),
    (
        "!= against a literal",
        "fn route(name: &str) -> bool { name != \"toil\" }",
        &["name comparison in fn route against \"toil\""],
    ),
    (
        "== against a const field",
        "fn route(name: &str) -> bool { name == fiddle_core::TOIL.0 }",
        &["name comparison in fn route against fiddle_core::TOIL.0"],
    ),
    (
        "== against a bare const",
        "fn route(name: &str) -> bool { name == TOIL.0 }",
        &["name comparison in fn route against TOIL.0"],
    ),
    (
        "== against a const method receiver",
        "fn route(name: &str) -> bool { name == TOIL.as_str() }",
        &["name comparison in fn route against TOIL"],
    ),
    (
        "comparison in an impl fn",
        "impl Router { fn route(&self, name: &str) -> bool { name == \"toil\" } }",
        &["name comparison in fn Router::route against \"toil\""],
    ),
    (
        "matches! on literals",
        "fn route(name: &str) -> bool { matches!(name, \"toil\" | \"checks\") }",
        &["matches! in fn route: name , \"toil\" | \"checks\""],
    ),
    (
        "std::matches! on a const",
        "fn route(name: &str) -> bool { std::matches!(name, TOIL) }",
        &["matches! in fn route: name , TOIL"],
    ),
    (
        "core::matches! on a literal",
        "fn route(name: &str) -> bool { core::matches!(name, \"toil\") }",
        &["matches! in fn route: name , \"toil\""],
    ),
    (
        "match arm on a literal",
        "fn route(name: &str) -> u8 { match name { \"toil\" => 1, _ => 0 } }",
        &["match arm in fn route on \"toil\""],
    ),
    (
        "match arm on a bare const",
        "fn route(name: &str) -> u8 { match name { TOIL => 1, _ => 0 } }",
        &["match arm in fn route on TOIL"],
    ),
    (
        "match arm on a const path",
        "fn route(name: &str) -> u8 { match name { crate::TOIL => 1, _ => 0 } }",
        &["match arm in fn route on crate::TOIL"],
    ),
    (
        "bare const inside |",
        "fn route(name: &str) -> u8 { match name { \"toil\" | CHECKS => 1, _ => 0 } }",
        &[
            "match arm in fn route on \"toil\"",
            "match arm in fn route on CHECKS",
        ],
    ),
    (
        "literal inside a tuple",
        "fn route(pair: (&str, u8)) -> u8 { match pair { (\"toil\", n) => n, _ => 0 } }",
        &["match arm in fn route on \"toil\""],
    ),
    (
        "literal inside a tuple struct",
        "fn route(name: Option<&str>) -> u8 { match name { Some(\"toil\") => 1, _ => 0 } }",
        &["match arm in fn route on \"toil\""],
    ),
    (
        "struct-field subpattern",
        "fn route(request: Request) -> u8 { match request { Request { kind: \"toil\", .. } => 1, _ => 0 } }",
        &["match arm in fn route on \"toil\""],
    ),
    (
        "x @ literal subpattern",
        "fn route(name: &str) -> u8 { match name { kind @ \"toil\" => kind.len() as u8, _ => 0 } }",
        &["match arm in fn route on \"toil\""],
    ),
    (
        "literal inside & and a slice",
        "fn route(names: &[&str]) -> u8 { match names { &[\"toil\", ..] => 1, _ => 0 } }",
        &["match arm in fn route on \"toil\""],
    ),
    (
        "if let on a literal",
        "fn route(name: &str) -> u8 { if let \"toil\" = name { 1 } else { 0 } }",
        &["let pattern in fn route on \"toil\""],
    ),
    (
        "while let on a const",
        "fn route(mut names: Vec<&str>) { while let Some(TOIL) = names.pop() {} }",
        &["let pattern in fn route on TOIL"],
    ),
    (
        "let else on a literal",
        "fn route(name: &str) -> u8 { let \"toil\" = name else { return 0 }; 1 }",
        &["let pattern in fn route on \"toil\""],
    ),
    (
        "guard on a literal",
        "fn route(name: &str) -> u8 { match name.len() { _ if name.starts_with(\"toil\") => 1, _ => 0 } }",
        &["match guard in fn route: if name . starts_with (\"toil\")"],
    ),
    (
        "guard with a name comparison counts twice",
        "fn route(name: &str) -> u8 { match name.len() { _ if name == \"toil\" => 1, _ => 0 } }",
        &[
            "match guard in fn route: if name == \"toil\"",
            "name comparison in fn route against \"toil\"",
        ],
    ),
    (
        "strict: comparison against a non-name const",
        "fn current(version: u32) -> bool { version != MARKER_VERSION }",
        &["name comparison in fn current against MARKER_VERSION"],
    ),
    (
        "strict: guard on an UPPER_CASE ident",
        "fn over(wanted: u32) -> u8 { match wanted { n if n > u32::MAX - 1 => 1, _ => 0 } }",
        &["match guard in fn over: if n > u32 :: MAX - 1"],
    ),
    (
        "strict: an UPPER_CASE binding is a const arm",
        "fn first(n: u8) -> u8 { match n { N => N } }",
        &["match arm in fn first on N"],
    ),
    (
        "strict: a bare-imported all-caps variant is a const arm",
        "fn route(kind: Kind) -> u8 { use Kind::*; match kind { TOIL => 1, _ => 0 } }",
        &["match arm in fn route on TOIL"],
    ),
];

const NOT_COUNTED: &[(&str, &str)] = &[
    (
        "dispatch through a fn call, a lookup table or a trait object",
        "fn route(name: &str, handler: &dyn Handler) -> u8 { lookup(name) + TABLE.get(name).copied().unwrap_or(0) + handler.run(name) }",
    ),
    (
        "name-free guard",
        "fn over(wanted: u32, max: Option<u32>) -> bool { match max { Some(max) if wanted > max => true, _ => false } }",
    ),
    (
        "char-class matches!",
        "fn allowed(c: char) -> bool { matches!(c, 'a'..='z' | '0'..='9' | '_' | '-') }",
    ),
    ("comparison of two bindings", "fn same(a: &str, b: &str) -> bool { a == b }"),
    (
        "if let on a binding",
        "fn route(name: Option<&str>) -> u8 { if let Some(found) = name { found.len() as u8 } else { 0 } }",
    ),
    ("plain let", "fn route() -> u8 { let n = 1; n }"),
    ("struct field", "struct Request { kind: String }"),
    ("type alias", "pub type Name = &'static str;"),
    (
        "item generated inside a macro",
        "macro_rules! make { () => { pub const TOIL: &str = \"toil\"; }; } make!();",
    ),
    (
        "comparison through an index on a const",
        "fn route(name: &str) -> bool { name == NAMES[0] }",
    ),
    (
        "comparison through a deref on a const",
        "fn route(name: &str) -> bool { name == *TOIL }",
    ),
    (
        "const range arm",
        "fn bucket(n: u8) -> u8 { match n { MIN..=MAX => 1, _ => 0 } }",
    ),
    (
        "== nested inside another macro",
        "fn check(name: &str) { assert!(name == \"toil\"); }",
    ),
    (
        "matches! nested inside another macro",
        "fn check(name: &str) { assert!(matches!(name, \"toil\")); }",
    ),
    (
        "mixed-case const in a pattern",
        "fn route(name: &str) -> u8 { match name { Toil => 1 } }",
    ),
];

const C67A234_BEFORE: &str = r#"
impl RequestKey {
    pub fn derive(
        work: &WorkKey,
        requirements: &str,
        observed: &[Direction],
        selected: &[&str],
    ) -> Result<RequestKey, IdentityError> {
        let selected = set("selected direction", selected.iter().copied())?;
        for id in &selected {
            match observed.iter().find(|direction| direction.id == *id) {
                None => return Err(IdentityError::UnobservedDirection(id.to_string())),
                Some(direction) if !direction.authorized => {
                    return Err(IdentityError::UnauthorizedDirection(id.to_string()))
                }
                Some(_) => {}
            }
        }
        todo!()
    }
}
"#;

const C67A234_AFTER: &str = r#"
impl RequestKey {
    pub fn derive(
        work: &WorkKey,
        requirements: &str,
        observed: &[Direction],
        selected: &[&str],
    ) -> Result<RequestKey, IdentityError> {
        set(
            "observed direction",
            observed.iter().map(|direction| direction.id.as_str()),
        )?;
        let selected = set("selected direction", selected.iter().copied())?;
        for id in &selected {
            match observed.iter().find(|direction| direction.id == *id) {
                None => return Err(IdentityError::UnobservedDirection(id.to_string())),
                Some(direction) if !direction.authorized => {
                    return Err(IdentityError::UnauthorizedDirection(id.to_string()))
                }
                Some(_) => {}
            }
        }
        todo!()
    }
}
"#;

#[test]
fn core_shape_counts_each_shape_the_bean_names() {
    let mismatched: Vec<String> = COUNTED
        .iter()
        .filter_map(|(label, source, expected)| {
            let found = sorted(added(&BTreeMap::new(), &shape(source)));
            let expected = sorted(expected.iter().map(|key| key.to_string()).collect());
            (found != expected).then(|| format!("{label}: expected {expected:?}, found {found:?}"))
        })
        .collect();
    assert!(
        mismatched.is_empty(),
        "{} of {} counted rows mismatched:\n{}",
        mismatched.len(),
        COUNTED.len(),
        mismatched.join("\n")
    );
}

#[test]
fn core_shape_counts_nothing_for_each_shape_the_bean_excludes() {
    let counted: Vec<String> = NOT_COUNTED
        .iter()
        .filter_map(|(label, source)| {
            let found = added(&BTreeMap::new(), &shape(source));
            (!found.is_empty()).then(|| format!("{label}: found {found:?}"))
        })
        .collect();
    assert!(
        counted.is_empty(),
        "{} of {} excluded rows counted:\n{}",
        counted.len(),
        NOT_COUNTED.len(),
        counted.join("\n")
    );
}

#[test]
fn core_shape_counts_nothing_for_the_c67a234_rule() {
    let before = shape(C67A234_BEFORE);
    let after = shape(C67A234_AFTER);
    assert_eq!(added(&before, &after), Vec::<String>::new());
}

#[test]
fn core_shape_counts_a_changed_value_of_an_existing_const_as_nothing() {
    let before = shape("pub const TOIL: &str = \"toil\";");
    let after = shape("pub const TOIL: &str = \"toil-v2\";");
    assert_eq!(added(&before, &after), Vec::<String>::new());
}

#[test]
fn core_shape_counts_an_edited_named_guard_as_an_addition() {
    let before = shape(
        "fn route(name: &str) -> u8 { match name.len() { _ if name == \"a\" => 1, _ => 0 } }",
    );
    let after = shape(
        "fn route(name: &str) -> u8 { match name.len() { _ if name == \"a\" || name == \"b\" => 1, _ => 0 } }",
    );
    assert_eq!(
        sorted(added(&before, &after)),
        vec![
            "match guard in fn route: if name == \"a\" || name == \"b\"".to_string(),
            "name comparison in fn route against \"b\"".to_string(),
        ]
    );
}

#[test]
fn core_shape_refuses_unparsable_source() {
    assert!(core_shape("fn broken( {").is_err());
}
