#!/usr/bin/env python3
"""Contract tests for the token-footprint baseline gate."""

import copy
import importlib.util
import json
import pathlib
import tempfile
import unittest
from unittest import mock


SCRIPT = pathlib.Path(__file__).with_name("check_token_footprint.py")
SPEC = importlib.util.spec_from_file_location("check_token_footprint", SCRIPT)
checker = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(checker)


def fixture(value=100):
    metric = {
        "request": {"bytes": value, "tokens": value},
        "response": {"bytes": value, "tokens": value},
        "total": {"bytes": value * 2, "tokens": value * 2},
        "model_visible": {"bytes": value, "tokens": value},
    }
    return {
        "schema_version": 1,
        "tokenizer": {
            "name": "o200k_base",
            "implementation": "tiktoken-rs",
            "version": "0.12.0",
            "vocab_fingerprint": "sha256:fixture",
        },
        "fixture_fingerprint": "sha256:fixture",
        "flows": {
            "zone_publish": {
                "flow_version": 1,
                "flow_fingerprint": "sha256:zone",
                "operations": {"zone_publish": copy.deepcopy(metric)},
                "total": copy.deepcopy(metric["total"]),
                "model_visible": copy.deepcopy(metric["model_visible"]),
            },
            "portal_projection": {
                "flow_version": 1,
                "flow_fingerprint": "sha256:portal",
                "operations": {"attach": copy.deepcopy(metric)},
                "total": copy.deepcopy(metric["total"]),
                "model_visible": copy.deepcopy(metric["model_visible"]),
            },
            "publish_to_widget": {
                "flow_version": 1,
                "flow_fingerprint": "sha256:widget",
                "operations": {"publish_to_widget": copy.deepcopy(metric)},
                "total": copy.deepcopy(metric["total"]),
                "model_visible": copy.deepcopy(metric["model_visible"]),
            },
        },
    }


def approve(document, budget=10_000):
    document["approval"] = {
        "status": "owner_approved",
        "decision_reference": "hud-test-decision",
    }
    document["budgets"] = {
        "flows": {name: budget for name in document["flows"]},
    }


class GateTests(unittest.TestCase):
    def test_exact_five_percent_is_warning_but_six_percent_fails(self):
        baseline = fixture()
        approve(baseline)
        at_limit = fixture(105)
        report = checker.compare(at_limit, baseline)
        self.assertEqual(report["status"], "warning")
        self.assertFalse(report["regressions"])
        self.assertEqual(report["warnings"][0]["absolute_delta"], 5)
        self.assertEqual(report["warnings"][0]["percentage_delta"], 5.0)

        over_limit = fixture(106)
        report = checker.compare(over_limit, baseline)
        self.assertEqual(report["status"], "failed")
        self.assertTrue(report["regressions"])
        self.assertEqual(report["regressions"][0]["absolute_delta"], 6)
        self.assertEqual(report["regressions"][0]["percentage_delta"], 6.0)

    def test_compares_every_operation_direction_and_flow_total(self):
        baseline = fixture()
        approve(baseline)
        measurement = fixture()
        measurement["flows"]["portal_projection"]["operations"]["attach"]["response"][
            "tokens"
        ] = 106
        measurement["flows"]["portal_projection"]["operations"]["attach"]["total"][
            "tokens"
        ] = 206
        measurement["flows"]["portal_projection"]["total"]["tokens"] = 206
        report = checker.compare(measurement, baseline)
        regression_paths = {entry["path"] for entry in report["regressions"]}
        warning_paths = {entry["path"] for entry in report["warnings"]}
        self.assertEqual(
            regression_paths,
            {"portal_projection.operations.attach.response.tokens"},
        )
        self.assertEqual(
            warning_paths,
            {
                "portal_projection.operations.attach.total.tokens",
                "portal_projection.total.tokens",
            },
        )

    def test_fingerprint_drift_is_incompatible_not_a_regression(self):
        baseline = fixture()
        approve(baseline)
        measurement = fixture()
        measurement["flows"]["zone_publish"]["flow_fingerprint"] = "sha256:changed"
        report = checker.compare(measurement, baseline)
        self.assertEqual(report["status"], "baseline_incompatible")
        self.assertFalse(report["regressions"])

    def test_missing_flow_fingerprint_on_both_sides_fails_closed(self):
        baseline = fixture()
        approve(baseline)
        measurement = fixture()
        del measurement["flows"]["portal_projection"]["flow_fingerprint"]
        del baseline["flows"]["portal_projection"]["flow_fingerprint"]

        report = checker.compare(measurement, baseline)

        self.assertEqual(report["status"], "baseline_incompatible")
        self.assertIn(
            "missing or invalid flow fingerprint: measurement:portal_projection",
            report["incompatibilities"],
        )
        self.assertIn(
            "missing or invalid flow fingerprint: baseline:portal_projection",
            report["incompatibilities"],
        )

    def test_empty_or_non_string_flow_fingerprint_fails_closed(self):
        for invalid_fingerprint in ("", "   ", 1):
            with self.subTest(invalid_fingerprint=invalid_fingerprint):
                baseline = fixture()
                approve(baseline)
                measurement = fixture()
                measurement["flows"]["portal_projection"][
                    "flow_fingerprint"
                ] = invalid_fingerprint
                baseline["flows"]["portal_projection"][
                    "flow_fingerprint"
                ] = invalid_fingerprint

                report = checker.compare(measurement, baseline)

                self.assertEqual(report["status"], "baseline_incompatible")
                self.assertIn(
                    "missing or invalid flow fingerprint: measurement:portal_projection",
                    report["incompatibilities"],
                )
                self.assertIn(
                    "missing or invalid flow fingerprint: baseline:portal_projection",
                    report["incompatibilities"],
                )

    def test_model_visible_tokens_over_budget_fail(self):
        baseline = fixture()
        approve(baseline, budget=100)
        self.assertEqual(checker.compare(fixture(), baseline)["status"], "passed")
        over = fixture()
        over["flows"]["zone_publish"]["operations"]["zone_publish"]["model_visible"][
            "tokens"
        ] = 101
        over["flows"]["zone_publish"]["model_visible"]["tokens"] = 101
        report = checker.compare(over, baseline)
        self.assertEqual(report["status"], "failed")
        self.assertEqual(
            report["budget_violations"],
            [{"flow": "zone_publish", "budget": 100, "measured": 101}],
        )

        # Keep both complete-choice ceilings independently fixed.
        for name, ceiling in (
            ("notification_choice", 120),
            ("notification_choice_wait", 90),
            ("notification_choice_labels", 85),
        ):
            choice_baseline = fixture()
            approve(choice_baseline, budget=100)
            choice_baseline["flows"][name] = copy.deepcopy(fixture(ceiling)["flows"]["zone_publish"])
            choice_baseline["budgets"]["flows"][name] = ceiling
            for tokens, expected in [(ceiling, "passed"), (ceiling + 1, "failed")]:
                with self.subTest(flow=name, choice_model_visible_tokens=tokens):
                    choice_measurement = copy.deepcopy(choice_baseline)
                    choice = choice_measurement["flows"][name]
                    choice["operations"]["zone_publish"]["model_visible"]["tokens"] = tokens
                    choice["model_visible"]["tokens"] = tokens
                    result = checker.compare(choice_measurement, choice_baseline)
                    self.assertEqual(result["status"], expected)
                    self.assertEqual(result["budget_violations"], [] if tokens == ceiling else [
                        {"flow": name, "budget": ceiling, "measured": ceiling + 1}
                    ])
            choice_baseline["budgets"]["flows"][name] = ceiling + 1
            self.assertIn(
                f"{name} budget must be {ceiling} model-visible tokens",
                checker.compare(choice_measurement, choice_baseline)["incompatibilities"],
            )

        # The action-limit candidate keeps its full request cost, while its
        # returned error shares the existing 60-token error ceiling.
        baseline["budgets"]["flows"]["error"] = 60
        for tokens, expected in [(60, "passed"), (61, "failed"), (None, "failed")]:
            with self.subTest(error_result_tokens=tokens):
                measurement = fixture()
                metric = measurement["flows"]["zone_publish"]["operations"]["zone_publish"]
                measurement["notification_action_limit_error"] = {
                    "transaction": copy.deepcopy(metric),
                    "result_text": {"bytes": 200, "tokens": tokens},
                }
                self.assertGreater(metric["model_visible"]["tokens"], 60)
                report = {"status": "passed", "incompatibilities": [], "budget_violations": []}
                checker.check_notification_error_result(measurement, baseline, report)
                self.assertEqual(report["status"], expected)
        report = {"status": "passed", "incompatibilities": [], "budget_violations": []}
        checker.check_notification_error_result(fixture(), baseline, report)
        self.assertEqual(report["status"], "failed")
        for candidate in [None, {}, {"transaction": {}, "result_text": {"bytes": 20, "tokens": True}}]:
            with self.subTest(malformed_candidate=candidate):
                measurement = fixture()
                measurement["notification_action_limit_error"] = candidate
                report = {"status": "baseline_incompatible", "incompatibilities": ["original"], "budget_violations": []}
                checker.check_notification_error_result(measurement, baseline, report)
                self.assertEqual(report["status"], "baseline_incompatible")
                self.assertEqual(report["incompatibilities"][0], "original")
                self.assertGreater(len(report["incompatibilities"]), 1)

    def test_missing_budgets_fail_closed(self):
        baseline = fixture()
        approve(baseline)
        del baseline["budgets"]
        report = checker.compare(fixture(), baseline)
        self.assertEqual(report["status"], "baseline_incompatible")
        self.assertIn("budgets", " ".join(report["incompatibilities"]))
        for budgets in [None, [], {"flows": None}, {"flows": []}, {}]:
            with self.subTest(malformed_budgets=budgets):
                baseline["budgets"] = budgets
                report = checker.compare(fixture(), baseline)
                original = report["incompatibilities"].copy()
                checker.check_notification_error_result(fixture(), baseline, report)
                self.assertEqual(report["status"], "baseline_incompatible")
                self.assertEqual(report["incompatibilities"][:len(original)], original)
                self.assertIn("missing or invalid error result ceiling", report["incompatibilities"])

    def test_unapproved_baseline_fails_closed(self):
        report = checker.compare(fixture(), fixture())
        self.assertEqual(report["status"], "baseline_incompatible")
        self.assertIn("owner-approved", " ".join(report["incompatibilities"]))

    def test_pending_review_baseline_warns_but_compares(self):
        baseline = fixture()
        approve(baseline)
        baseline["approval"]["status"] = "pending_owner_review"
        report = checker.compare(fixture(), baseline)
        self.assertEqual(report["status"], "warning")
        self.assertEqual(report["approval"], "pending_owner_review")
        approve(baseline, budget=1)
        baseline["approval"]["status"] = "pending_owner_review"
        self.assertEqual(checker.compare(fixture(), baseline)["status"], "failed")

    def test_unknown_approval_status_fails_closed(self):
        baseline = fixture()
        approve(baseline)
        baseline["approval"]["status"] = "approved"
        report = checker.compare(fixture(), baseline)
        self.assertEqual(report["status"], "baseline_incompatible")

    def test_missing_metric_fails_closed_as_incompatible(self):
        baseline = fixture()
        approve(baseline)
        measurement = fixture()
        del measurement["flows"]["publish_to_widget"]["total"]["tokens"]
        report = checker.compare(measurement, baseline)
        self.assertEqual(report["status"], "baseline_incompatible")
        self.assertIn("missing or invalid integer metric", " ".join(report["incompatibilities"]))

    def test_approved_baseline_requires_decision_reference(self):
        baseline = fixture()
        baseline["approval"] = {"status": "owner_approved"}
        report = checker.compare(fixture(), baseline)
        self.assertEqual(report["status"], "baseline_incompatible")
        self.assertIn("decision reference", " ".join(report["incompatibilities"]))

    def test_flow_version_drift_is_incompatible(self):
        baseline = fixture()
        approve(baseline)
        measurement = fixture()
        measurement["flows"]["portal_projection"]["flow_version"] = 2
        report = checker.compare(measurement, baseline)
        self.assertEqual(report["status"], "baseline_incompatible")
        self.assertIn("flow version changed", " ".join(report["incompatibilities"]))

    def test_inconsistent_operation_and_flow_totals_fail_closed(self):
        baseline = fixture()
        approve(baseline)
        measurement = fixture()
        measurement["flows"]["zone_publish"]["operations"]["zone_publish"][
            "total"
        ]["tokens"] += 1
        measurement["flows"]["publish_to_widget"]["total"]["bytes"] += 1
        report = checker.compare(measurement, baseline)
        self.assertEqual(report["status"], "baseline_incompatible")
        reasons = " ".join(report["incompatibilities"])
        self.assertIn("operation total mismatch", reasons)
        self.assertIn("flow total mismatch", reasons)


class CandidatePacketTests(unittest.TestCase):
    def setUp(self):
        self.root = SCRIPT.parents[2]
        self.candidate = json.loads(
            (self.root / "scripts/ci/token_footprint_baseline.json").read_text(
                encoding="utf-8"
            )
        )

    def test_candidate_has_review_provenance(self):
        approval = self.candidate["approval"]
        self.assertIn(approval["status"], checker.APPROVAL_STATUSES)
        self.assertTrue(approval["decision_reference"].strip())

    def test_baseline_budgets_match_api_targets(self):
        self.assertEqual(
            self.candidate["budgets"]["flows"],
            {
                "tools_list": 900,
                "discover": 150,
                "zone_publish": 80,
                "widget_publish": 80,
                "portal": 250,
                "portal_ask_wait": 90,
                "error": 60,
                "notification_choice": 120,
                "notification_choice_wait": 90,
                "notification_choice_labels": 85,
            },
        )

    def test_candidate_is_accepted_by_fail_closed_gate(self):
        report = checker.compare(copy.deepcopy(self.candidate), self.candidate)
        expected = (
            "passed" if self.candidate["approval"]["status"] == "owner_approved"
            else "warning"
        )
        self.assertEqual(report["status"], expected)
        self.assertFalse(report["incompatibilities"])
        self.assertFalse(report["warnings"] or report["regressions"])

        # Synthetic CLI fixture tests wiring; it is not calibration evidence.
        measurement = copy.deepcopy(self.candidate)
        measurement["notification_action_limit_error"] = {
            "transaction": copy.deepcopy(self.candidate["flows"]["error"]["operations"]["hud_publish"]),
            "result_text": {"bytes": 200, "tokens": 60},
        }
        measurement["client_layer"] = {
            "skill_bodies": {
                "th-hud-publish": {"bytes": 3500, "tokens": 986},
                "hud-projection": {"bytes": 3000, "tokens": 900},
            },
            "model_turns": {
                name: 0 if name == "tools_list" else len(flow["operations"])
                for name, flow in measurement["flows"].items()
            },
        }
        with tempfile.TemporaryDirectory() as directory:
            measurement_path = pathlib.Path(directory) / "measurement.json"
            report_path = pathlib.Path(directory) / "report.json"
            args = [str(SCRIPT), "--measurement", str(measurement_path),
                    "--baseline", str(self.root / "scripts/ci/token_footprint_baseline.json"),
                    "--output", str(report_path)]
            for tokens, exit_code in [(60, 0), (61, 1), (None, 1)]:
                with self.subTest(cli_error_result_tokens=tokens):
                    measurement["notification_action_limit_error"]["result_text"]["tokens"] = tokens
                    measurement_path.write_text(json.dumps(measurement), encoding="utf-8")
                    with mock.patch("sys.argv", args), mock.patch("sys.stdout"):
                        self.assertEqual(checker.main(), exit_code)
                    actual = json.loads(report_path.read_text(encoding="utf-8"))
                    # Synthetic th-hud-publish sits at the effective 986-token
                    # session-flow ceiling (+6 over baseline 980 -> warning, exit 0).
                    self.assertEqual(actual["status"], "warning" if exit_code == 0 else "failed")
                    self.assertEqual(actual["client_layer"], {
                        "skill_body_ceiling": 1000, **measurement["client_layer"]
                    })
                    self.assertEqual(
                        actual["session_flows"]["one_question_session"]["model_visible"]["tokens"],
                        986 + 699 + 65,
                    )
                    self.assertEqual(
                        actual["session_flows"]["twenty_turn_portal_session"]["model_visible"]["tokens"],
                        900 + 699 + 266 + 20 * 58 + 2 * 43 + 2 * 20 + 16,
                    )

            # SKILL_BODY_CEILING (1000) boundary checked independently of the
            # tighter one_question_session <= 1750 budget (1000 passes, 1001 fails).
            ceiling_baseline = copy.deepcopy(self.candidate)
            ceiling_baseline["budgets"]["session_flows"]["one_question_session"] = 2000
            ceiling_baseline_path = pathlib.Path(directory) / "ceiling_baseline.json"
            ceiling_baseline_path.write_text(json.dumps(ceiling_baseline), encoding="utf-8")
            ceiling_args = [str(SCRIPT), "--measurement", str(measurement_path),
                            "--baseline", str(ceiling_baseline_path),
                            "--output", str(report_path)]
            measurement["notification_action_limit_error"]["result_text"]["tokens"] = 60
            measurement["client_layer"]["skill_bodies"]["th-hud-publish"]["tokens"] = 1000
            measurement_path.write_text(json.dumps(measurement), encoding="utf-8")
            with mock.patch("sys.argv", ceiling_args), mock.patch("sys.stdout"):
                self.assertEqual(checker.main(), 0)

            # One token over SKILL_BODY_CEILING fails, as does missing or
            # malformed measurement evidence.
            valid = copy.deepcopy(measurement["client_layer"])
            valid["skill_bodies"]["th-hud-publish"]["tokens"] = 986
            for mutation in ("missing", "skill", "turn", "coverage", "ceiling"):
                with self.subTest(client_layer=mutation):
                    measurement["client_layer"] = copy.deepcopy(valid)
                    if mutation == "missing":
                        del measurement["client_layer"]
                    elif mutation == "skill":
                        measurement["client_layer"]["skill_bodies"]["hud-projection"]["tokens"] = None
                    elif mutation == "turn":
                        measurement["client_layer"]["model_turns"]["discover"] = True
                    elif mutation == "ceiling":
                        measurement["client_layer"]["skill_bodies"]["th-hud-publish"]["tokens"] = 1001
                    else:
                        del measurement["client_layer"]["model_turns"]["discover"]
                    measurement_path.write_text(json.dumps(measurement), encoding="utf-8")
                    with mock.patch("sys.argv", args), mock.patch("sys.stdout"):
                        self.assertEqual(checker.main(), 1)
                    failed = json.loads(report_path.read_text())
                    self.assertEqual(failed["status"], "failed")
                    if mutation == "ceiling":
                        self.assertIn(
                            "skill body th-hud-publish is 1001 tokens, over the 1000-token ceiling",
                            " ".join(failed["incompatibilities"]),
                        )

    def test_session_flows_enforce_budgets_regressions_and_fail_closed(self):
        def make_pair():
            baseline = copy.deepcopy(self.candidate)
            baseline["approval"]["status"] = "owner_approved"
            measurement = copy.deepcopy(self.candidate)
            measurement["client_layer"] = {
                "skill_bodies": {
                    "th-hud-publish": {"bytes": 3465, "tokens": 980},
                    "hud-projection": {"bytes": 3327, "tokens": 904},
                },
                "model_turns": {
                    name: 0 if name == "tools_list" else len(flow["operations"])
                    for name, flow in measurement["flows"].items()
                },
            }
            return measurement, baseline

        def empty_report(status="passed"):
            return {
                "status": status,
                "incompatibilities": [],
                "budget_violations": [],
                "regressions": [],
                "warnings": [],
                "improvements": [],
            }

        # Exact baseline match passes cleanly with expected headroom.
        measurement, baseline = make_pair()
        report = empty_report()
        checker.check_session_flows(measurement, baseline, report)
        self.assertEqual(report["status"], "passed")
        self.assertEqual(report["budget_violations"], [])
        self.assertEqual(report["regressions"], [])
        self.assertEqual(report["warnings"], [])
        self.assertEqual(
            report["session_flows"]["one_question_session"]["model_visible"],
            {"bytes": 6645, "tokens": 1744},
        )
        self.assertEqual(
            report["session_flows"]["one_question_session"]["budget"], 1750
        )
        self.assertEqual(
            report["session_flows"]["one_question_session"]["headroom_tokens"], 6
        )
        self.assertNotIn(
            "post_cheaper_ask_target",
            report["session_flows"]["one_question_session"],
        )
        self.assertEqual(
            report["session_flows"]["twenty_turn_portal_session"]["model_visible"],
            {"bytes": 11725, "tokens": 3171},
        )
        self.assertEqual(
            report["session_flows"]["twenty_turn_portal_session"]["budget"], 3346
        )
        self.assertEqual(
            report["session_flows"]["twenty_turn_portal_session"]["headroom_tokens"],
            175,
        )

        # Budget violation fails closed on either session flow.
        for flow_name, skill_key, ceiling in (
            ("one_question_session", "th-hud-publish", 1750),
            ("twenty_turn_portal_session", "hud-projection", 3346),
        ):
            with self.subTest(budget_violation=flow_name):
                measurement, baseline = make_pair()
                # Pin baseline equal to ceiling so this checks budget independently.
                baseline["session_flows"][flow_name]["model_visible"]["tokens"] = ceiling
                delta_needed = (
                    ceiling
                    - self.candidate["session_flows"][flow_name]["model_visible"]["tokens"]
                    + 1
                )
                measurement["client_layer"]["skill_bodies"][skill_key]["tokens"] += delta_needed
                report = empty_report()
                checker.check_session_flows(measurement, baseline, report)
                self.assertEqual(report["status"], "failed")
                self.assertEqual(
                    report["budget_violations"],
                    [
                        {
                            "flow": f"session_flows.{flow_name}",
                            "budget": ceiling,
                            "measured": ceiling + 1,
                        }
                    ],
                )

        # Regression (>5% fails), warning (<=5% warns), and improvement (<0 passes).
        for label, delta, expected_status, bucket in (
            ("improvement", -20, "passed", "improvements"),
            ("within_5pct_warning", 40, "warning", "warnings"),
            ("over_5pct_regression", 110, "failed", "regressions"),
        ):
            with self.subTest(drift=label):
                measurement, baseline = make_pair()
                baseline["budgets"]["session_flows"]["one_question_session"] = 5000
                measurement["client_layer"]["skill_bodies"]["th-hud-publish"]["tokens"] += delta
                report = empty_report()
                checker.check_session_flows(measurement, baseline, report)
                self.assertEqual(report["status"], expected_status)
                self.assertEqual(
                    [entry["path"] for entry in report[bucket]],
                    ["session_flows.one_question_session.model_visible.tokens"],
                )

        # Missing or malformed baseline/measurement inputs fail closed and preserve
        # baseline_incompatible status.
        for mutation in (
            "missing_budgets",
            "bool_budget",
            "missing_session_flows",
            "invalid_target_bool",
            "invalid_target_negative",
            "missing_prod_discovery",
            "missing_portal_op",
        ):
            with self.subTest(fail_closed=mutation):
                measurement, baseline = make_pair()
                if mutation == "missing_budgets":
                    del baseline["budgets"]["session_flows"]
                elif mutation == "bool_budget":
                    baseline["budgets"]["session_flows"]["one_question_session"] = True
                elif mutation == "missing_session_flows":
                    del baseline["session_flows"]
                elif mutation == "invalid_target_bool":
                    baseline["session_flows"]["one_question_session"]["post_cheaper_ask_target"] = True
                elif mutation == "invalid_target_negative":
                    baseline["session_flows"]["one_question_session"]["post_cheaper_ask_target"] = -1
                elif mutation == "missing_prod_discovery":
                    del baseline["production_discovery"]["new"]["model_visible"]
                elif mutation == "missing_portal_op":
                    del measurement["flows"]["portal"]["operations"]["4_clear"]
                report = empty_report(status="baseline_incompatible")
                report["incompatibilities"].append("original")
                checker.check_session_flows(measurement, baseline, report)
                self.assertEqual(report["status"], "baseline_incompatible")
                self.assertEqual(report["incompatibilities"][0], "original")
                self.assertGreater(len(report["incompatibilities"]), 1)

                passed_report = empty_report(status="passed")
                checker.check_session_flows(measurement, baseline, passed_report)
                self.assertEqual(passed_report["status"], "failed")
                self.assertTrue(passed_report["incompatibilities"])

    def test_owner_approval_makes_candidate_pass(self):
        approved = copy.deepcopy(self.candidate)
        approved["approval"]["status"] = "owner_approved"
        report = checker.compare(copy.deepcopy(self.candidate), approved)
        self.assertEqual(report["status"], "passed")


if __name__ == "__main__":
    unittest.main()
