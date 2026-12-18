import unittest

from mutation_score import Mutation, apply_mutation, classify


class MutationScoreTest(unittest.TestCase):
    def test_applies_exactly_one_change_from_the_original(self):
        mutation = Mutation("boundary", "a < b", "a <= b")
        self.assertEqual(apply_mutation("if a < b {}", mutation), "if a <= b {}")
        for text in ("if a > b {}", "(a < b) && (a < b)"):
            with self.subTest(text=text), self.assertRaisesRegex(ValueError, "boundary"):
                apply_mutation(text, mutation)

    def test_verified_survivor_requires_a_successful_report(self):
        report = {
            "schema_version": 1, "exit_code": 0, "passed": True,
            "conformance": {"fixture_cases_executed": 2, "random_valid_cases_executed": 1000},
        }
        self.assertEqual(classify("boundary", 0, report), {
            "mutation": "boundary",
            "status": "survived",
            "stage": None,
            "hint": "Exercise the mutated input with a fixture and review generation bounds and post.",
            "fixtures_executed": 2,
            "random_valid_executed": 1000,
        })

    def test_detection_reports_where_the_counterexample_was_found(self):
        for stage in ("fixtures", "proptest"):
            report = {
                "schema_version": 1, "exit_code": 3, "passed": False,
                "failed_stage": "conformance", "stage": stage, "code": "RESULT_TAG_MISMATCH",
            }
            with self.subTest(stage=stage):
                self.assertEqual(classify("boundary", 3, report), {
                    "mutation": "boundary", "status": "detected", "stage": stage,
                    "code": "RESULT_TAG_MISMATCH",
                })

    def test_errors_do_not_count_as_detections_or_survivors(self):
        for exit_code, report in (
            (2, {"schema_version": 1, "exit_code": 2}),
            (3, {"schema_version": 1, "exit_code": 3, "failed_stage": "drift"}),
            (0, {"schema_version": 2, "exit_code": 0, "passed": True}),
            (0, {"schema_version": 1, "exit_code": 3, "passed": False}),
            (0, {"schema_version": 1, "exit_code": 0, "passed": False}),
            (0, {"schema_version": 1, "exit_code": 0, "passed": True}),
            (0, {"schema_version": 1, "exit_code": 0, "passed": True,
                 "conformance": {"fixture_cases_executed": 2, "random_valid_cases_executed": 999}}),
        ):
            with self.subTest(exit_code=exit_code, report=report), self.assertRaises(ValueError):
                classify("boundary", exit_code, report)


if __name__ == "__main__":
    unittest.main()
