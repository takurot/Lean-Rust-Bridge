use crate::verify::{StageStatus, VerifyReport};
use std::fmt::Write as _;

pub(crate) fn render(reports: &[VerifyReport]) -> String {
    let mut xml = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<testsuites>\n");
    for report in reports {
        render_suite(&mut xml, report);
    }
    xml.push_str("</testsuites>\n");
    xml
}

fn render_suite(xml: &mut String, report: &VerifyReport) {
    let mut cases = vec![
        ("config", report.stages.config),
        ("drift", report.stages.drift),
        ("audit", report.stages.audit),
        ("rust_build", report.stages.rust_build),
        ("conformance", report.stages.conformance),
    ];
    if !report.passed
        && !cases
            .iter()
            .any(|(_, status)| *status == StageStatus::Failed)
    {
        cases.push(("verify", StageStatus::Failed));
    }
    let failures = cases
        .iter()
        .filter(|(_, s)| *s == StageStatus::Failed)
        .count();
    let skipped = cases
        .iter()
        .filter(|(_, s)| *s == StageStatus::Skipped)
        .count();
    let target = escape(report.target.as_deref().unwrap_or("lean-bridge"));
    let duration_ms = report.duration_ms;
    let _ = writeln!(
        xml,
        "  <testsuite name=\"{target}\" tests=\"{}\" failures=\"{failures}\" errors=\"0\" skipped=\"{skipped}\" time=\"{}.{:03}\">",
        cases.len(),
        duration_ms / 1000,
        duration_ms % 1000,
    );
    for (stage, status) in cases {
        let _ = write!(
            xml,
            "    <testcase classname=\"{target}\" name=\"{stage}\">"
        );
        match status {
            StageStatus::Passed => {}
            StageStatus::Skipped => xml.push_str("<skipped/>"),
            StageStatus::Failed => render_failure(xml, report),
        }
        xml.push_str("</testcase>\n");
    }
    xml.push_str("  </testsuite>\n");
}

fn render_failure(xml: &mut String, report: &VerifyReport) {
    let category = match report.exit_code {
        1 => "Generated file drift",
        2 => "Proof audit failure",
        3 => "Conformance counterexample",
        4 => "Configuration or syntax error",
        5 => "Rust build failure",
        6 => "Runtime or IPC failure",
        7 => "Insufficient valid cases",
        _ => "Verification failure",
    };
    let _ = write!(
        xml,
        "<failure type=\"exit_{}\" message=\"{category}\">",
        report.exit_code
    );
    if let Some(failure) = &report.failure {
        let _ = writeln!(
            xml,
            "{}. Counterexample: {}",
            failure.code,
            escape(&failure.replay_file)
        );
    }
    for diagnostic in &report.diagnostics {
        let _ = writeln!(
            xml,
            "{}: {}",
            escape(&diagnostic.code),
            escape(&diagnostic.reason)
        );
        if let Some(path) = &diagnostic.path {
            let _ = writeln!(xml, "{}", escape(path));
        }
    }
    xml.push_str("</failure>");
}

fn escape(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            '\t' => escaped.push_str("&#9;"),
            '\n' => escaped.push_str("&#10;"),
            '\r' => escaped.push_str("&#13;"),
            '\u{20}'..='\u{D7FF}' | '\u{E000}'..='\u{FFFD}' | '\u{10000}'..='\u{10FFFF}' => {
                escaped.push(ch);
            }
            _ => escaped.push('\u{FFFD}'),
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::verify::{ExecutionHashes, ExecutionRecord, StagesReport, ToolVersions};

    #[test]
    fn renders_success_and_exit_categories() {
        let mut report = VerifyReport {
            schema_version: 1,
            target: Some("A&B".to_owned()),
            run_id: String::new(),
            ir_digest: None,
            exit_code: 0,
            passed: true,
            failed_stage: None,
            stages: StagesReport {
                config: StageStatus::Passed,
                drift: StageStatus::Passed,
                audit: StageStatus::Passed,
                rust_build: StageStatus::Passed,
                conformance: StageStatus::Passed,
            },
            duration_ms: 1234,
            seed: None,
            rng_algorithm: String::new(),
            audit: None,
            conformance: None,
            failure: None,
            counterexample: None,
            diagnostics: Vec::new(),
            execution_record: ExecutionRecord {
                hashes: ExecutionHashes::default(),
                tool_versions: ToolVersions {
                    lean_bridge: String::new(),
                    rustc: None,
                    cargo: None,
                    lake: None,
                    lean: None,
                },
                build_profile: String::new(),
                cargo_locked: false,
            },
        };
        let xml = render(std::slice::from_ref(&report));
        assert!(xml.contains("name=\"A&amp;B\" tests=\"5\" failures=\"0\""));
        assert!(xml.contains("time=\"1.234\""));
        assert_eq!(xml.matches("<testcase ").count(), 5);
        assert!(!xml.contains("<failure"));

        report.passed = false;
        for exit in 1..=7 {
            report.exit_code = exit;
            let xml = render(std::slice::from_ref(&report));
            assert!(xml.contains("tests=\"6\" failures=\"1\""));
            assert!(xml.contains(&format!("<failure type=\"exit_{exit}\"")));
        }
    }

    #[test]
    fn replaces_xml_10_forbidden_characters() {
        assert_eq!(escape("a\0\u{ffff}\t<"), "a��&#9;&lt;");
    }
}
