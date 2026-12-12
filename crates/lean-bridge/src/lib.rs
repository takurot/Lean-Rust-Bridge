//! CLI and Phase 0 AST smoke-check utilities for Lean-Rust-Bridge.

use thiserror::Error;

/// Errors raised by `lean-bridge` CLI helpers.
#[derive(Debug, Error)]
pub enum CliError {
    #[error("Rust syntax parse error: {0}")]
    Syntax(#[from] syn::Error),
    #[error("unknown command: {0}")]
    UnknownCommand(String),
}

/// Smoke-checks `syn` parsing compatibility for Phase 0 MSRV verification.
pub fn count_annotated_items(rust_source: &str) -> Result<usize, CliError> {
    let file = syn::parse_file(rust_source)?;
    let count = file
        .items
        .iter()
        .filter(|item| {
            let attrs = match item {
                syn::Item::Struct(s) => &s.attrs,
                syn::Item::Enum(e) => &e.attrs,
                syn::Item::Fn(f) => &f.attrs,
                _ => return false,
            };
            attrs.iter().any(|attr| attr.path().is_ident("doc"))
        })
        .count();
    Ok(count)
}

/// Runs the minimal Phase 0 CLI command dispatcher.
pub fn run_cli<I, S>(args: I) -> Result<String, CliError>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut iter = args.into_iter().map(Into::into);
    let _bin = iter.next();
    match iter.next().as_deref() {
        None | Some("--version") | Some("version") => {
            Ok(format!("lean-bridge {}", env!("CARGO_PKG_VERSION")))
        }
        Some("info") => Ok(format!(
            "lean-bridge {} (Phase 0 PoC)",
            env!("CARGO_PKG_VERSION")
        )),
        Some(other) => Err(CliError::UnknownCommand(other.to_owned())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn syn_smoke_check_counts_counter_items() {
        let src = r#"
/// @lean_bridge model
pub struct State { pub count: u8 }
/// @lean_bridge transition
pub fn step(s: State) -> State { s }
"#;
        assert_eq!(count_annotated_items(src).unwrap(), 2);
        assert!(count_annotated_items("fn broken( {").is_err());
    }

    #[test]
    fn cli_commands_work() {
        assert!(run_cli(["lean-bridge"]).unwrap().contains("lean-bridge"));
        assert!(run_cli(["lean-bridge", "info"])
            .unwrap()
            .contains("Phase 0"));
        assert!(run_cli(["lean-bridge", "unknown"]).is_err());
    }
}
