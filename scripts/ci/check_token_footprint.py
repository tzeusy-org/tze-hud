#!/usr/bin/env python3
"""Fail-closed token-footprint regression gate for deterministic MCP flows."""

import argparse
import json
import pathlib
import sys


METRIC_NAMES = ("bytes", "tokens")
SIDES = ("request", "response", "total", "model_visible")
# A baseline the owner has approved, or one awaiting their review in its PR.
# A pending baseline is compared in full but never reports better than
# "warning". Any other status fails closed.
APPROVAL_STATUSES = ("owner_approved", "pending_owner_review")
FLOW_SIDES = ("total", "model_visible")


def _incompatibility_checks(measurement, baseline):
    reasons = []
    approval = baseline.get("approval", {})
    if approval.get("status") not in APPROVAL_STATUSES:
        reasons.append("baseline is not owner-approved or pending owner review")
    elif not isinstance(approval.get("decision_reference"), str) or not approval[
        "decision_reference"
    ].strip():
        reasons.append("baseline approval is missing a decision reference")
    for field in ("schema_version", "tokenizer", "fixture_fingerprint"):
        if field not in measurement or field not in baseline:
            reasons.append(f"missing compatibility field: {field}")
        elif measurement[field] != baseline[field]:
            reasons.append(f"compatibility field changed: {field}")
    measured_flows = measurement.get("flows")
    baseline_flows = baseline.get("flows")
    if not isinstance(measured_flows, dict) or not isinstance(baseline_flows, dict):
        reasons.append("missing flows object")
        return reasons
    if set(measured_flows) != set(baseline_flows):
        reasons.append("flow set changed")
        return reasons
    for flow_name in sorted(baseline_flows):
        measured = measured_flows[flow_name]
        expected = baseline_flows[flow_name]
        if not isinstance(measured, dict) or not isinstance(expected, dict):
            reasons.append(f"invalid flow object: {flow_name}")
            continue
        measured_flow_version = measured.get("flow_version")
        expected_flow_version = expected.get("flow_version")
        if not isinstance(measured_flow_version, int) or isinstance(
            measured_flow_version, bool
        ):
            reasons.append(f"missing or invalid flow version: measurement:{flow_name}")
        if not isinstance(expected_flow_version, int) or isinstance(
            expected_flow_version, bool
        ):
            reasons.append(f"missing or invalid flow version: baseline:{flow_name}")
        if measured_flow_version != expected_flow_version:
            reasons.append(f"flow version changed: {flow_name}")
        measured_fingerprint = measured.get("flow_fingerprint")
        expected_fingerprint = expected.get("flow_fingerprint")
        fingerprints_valid = True
        for label, fingerprint in (
            ("measurement", measured_fingerprint),
            ("baseline", expected_fingerprint),
        ):
            if not isinstance(fingerprint, str) or not fingerprint.strip():
                reasons.append(
                    f"missing or invalid flow fingerprint: {label}:{flow_name}"
                )
                fingerprints_valid = False
        if fingerprints_valid and measured_fingerprint != expected_fingerprint:
            reasons.append(f"flow fingerprint changed: {flow_name}")
        measured_ops = measured.get("operations")
        expected_ops = expected.get("operations")
        if not isinstance(measured_ops, dict) or not isinstance(expected_ops, dict):
            reasons.append(f"missing operations object: {flow_name}")
        elif set(measured_ops) != set(expected_ops):
            reasons.append(f"operation set changed: {flow_name}")
        else:
            for operation_name in sorted(expected_ops):
                for label, operation in (
                    ("measurement", measured_ops[operation_name]),
                    ("baseline", expected_ops[operation_name]),
                ):
                    reasons.extend(
                        _validate_operation(
                            operation,
                            f"{label}:{flow_name}.{operation_name}",
                        )
                    )
                    reasons.extend(
                        _validate_operation_total(
                            operation,
                            f"{label}:{flow_name}.{operation_name}",
                        )
                    )
        for label, flow in (("measurement", measured), ("baseline", expected)):
            for side in FLOW_SIDES:
                reasons.extend(
                    _validate_counts(flow.get(side), f"{label}:{flow_name}.{side}")
                )
            reasons.extend(_validate_flow_total(flow, f"{label}:{flow_name}"))
    budgets = baseline.get("budgets")
    if not isinstance(budgets, dict) or not isinstance(budgets.get("flows"), dict):
        reasons.append("baseline is missing budgets")
    elif set(budgets["flows"]) != set(baseline_flows):
        reasons.append("budget flow set does not match baseline flows")
    for flow_name, required in (
        ("notification_choice", 120),
        ("notification_choice_wait", 90),
        ("notification_choice_labels", 85),
        ("portal_ask_wait", 90),
    ):
        if flow_name not in measured_flows:
            continue
        ceiling = (
            budgets.get("flows", {}).get(flow_name)
            if isinstance(budgets, dict) else None
        )
        if ceiling != required:
            reasons.append(f"{flow_name} budget must be {required} model-visible tokens")
    return reasons


def _validate_operation(operation, path):
    if not isinstance(operation, dict):
        return [f"invalid operation object: {path}"]
    reasons = []
    for side in SIDES:
        reasons.extend(_validate_counts(operation.get(side), f"{path}.{side}"))
    return reasons


def _validate_counts(counts, path):
    if not isinstance(counts, dict):
        return [f"missing counts object: {path}"]
    reasons = []
    for metric in METRIC_NAMES:
        value = counts.get(metric)
        if not isinstance(value, int) or isinstance(value, bool) or value < 0:
            reasons.append(f"missing or invalid integer metric: {path}.{metric}")
    return reasons


def _metric(counts, metric):
    if not isinstance(counts, dict):
        return None
    value = counts.get(metric)
    if not isinstance(value, int) or isinstance(value, bool) or value < 0:
        return None
    return value


def _validate_operation_total(operation, path):
    if not isinstance(operation, dict):
        return []
    reasons = []
    for metric in METRIC_NAMES:
        request = _metric(operation.get("request"), metric)
        response = _metric(operation.get("response"), metric)
        total = _metric(operation.get("total"), metric)
        if None not in (request, response, total) and total != request + response:
            reasons.append(f"operation total mismatch: {path}.{metric}")
    return reasons


def _validate_flow_total(flow, path):
    if not isinstance(flow, dict) or not isinstance(flow.get("operations"), dict):
        return []
    reasons = []
    for side in FLOW_SIDES:
        for metric in METRIC_NAMES:
            total = _metric(flow.get(side), metric)
            operation_totals = [
                _metric(operation.get(side), metric)
                for operation in flow["operations"].values()
                if isinstance(operation, dict)
            ]
            if (
                total is not None
                and len(operation_totals) == len(flow["operations"])
                and all(value is not None for value in operation_totals)
                and total != sum(operation_totals)
            ):
                label = "flow total" if side == "total" else f"flow {side}"
                reasons.append(f"{label} mismatch: {path}.{metric}")
    return reasons


def _metric_values(document):
    for flow_name, flow in sorted(document["flows"].items()):
        for operation_name, operation in sorted(flow["operations"].items()):
            for side in SIDES:
                for metric in METRIC_NAMES:
                    path = f"{flow_name}.operations.{operation_name}.{side}.{metric}"
                    yield path, operation[side][metric]
        for side in FLOW_SIDES:
            for metric in METRIC_NAMES:
                yield f"{flow_name}.{side}.{metric}", flow[side][metric]


def _budget_violations(measurement, baseline):
    """Hard ceilings on each flow's model-visible tokens (docs/api.md)."""
    violations = []
    for flow_name, ceiling in sorted(baseline["budgets"]["flows"].items()):
        measured = measurement["flows"][flow_name]["model_visible"]["tokens"]
        if measured > ceiling:
            violations.append(
                {"flow": flow_name, "budget": ceiling, "measured": measured}
            )
    return violations


def compare(measurement, baseline):
    """Compare every integer metric using exact 5% arithmetic."""
    incompatibilities = _incompatibility_checks(measurement, baseline)
    if incompatibilities:
        return {
            "schema_version": 1,
            "status": "baseline_incompatible",
            "threshold_percent": 5,
            "incompatibilities": incompatibilities,
            "budget_violations": [],
            "regressions": [],
            "warnings": [],
            "improvements": [],
        }

    measured = dict(_metric_values(measurement))
    expected = dict(_metric_values(baseline))
    if set(measured) != set(expected):
        return {
            "schema_version": 1,
            "status": "baseline_incompatible",
            "threshold_percent": 5,
            "incompatibilities": ["metric set changed"],
            "budget_violations": [],
            "regressions": [],
            "warnings": [],
            "improvements": [],
        }

    regressions = []
    warnings = []
    improvements = []
    for path in sorted(expected):
        baseline_value = expected[path]
        measured_value = measured[path]
        absolute_delta = measured_value - baseline_value
        percentage_delta = (
            None
            if baseline_value == 0
            else round(absolute_delta * 100 / baseline_value, 6)
        )
        entry = {
            "path": path,
            "baseline": baseline_value,
            "measured": measured_value,
            "absolute_delta": absolute_delta,
            "percentage_delta": percentage_delta,
        }
        if measured_value * 100 > baseline_value * 105:
            regressions.append(entry)
        elif measured_value > baseline_value:
            warnings.append(entry)
        elif measured_value < baseline_value:
            improvements.append(entry)

    budget_violations = _budget_violations(measurement, baseline)
    approval = baseline["approval"]["status"]
    status = (
        "failed"
        if regressions or budget_violations
        else "warning" if warnings or approval != "owner_approved" else "passed"
    )
    return {
        "schema_version": 1,
        "status": status,
        "approval": approval,
        "threshold_percent": 5,
        "incompatibilities": [],
        "budget_violations": budget_violations,
        "regressions": regressions,
        "warnings": warnings,
        "improvements": improvements,
    }


def check_notification_error_result(measurement, baseline, report):
    """Check the executed candidate's result using the existing error ceiling.

    Canonical flow comparison still counts the whole model-visible exchange.
    This extra candidate also retains those costs, but caller-supplied action
    lists are unbounded; only its returned error text has the result ceiling.
    """
    name = "notification_action_limit_error"
    candidate = measurement.get(name)
    if not isinstance(candidate, dict):
        reasons = [f"missing error candidate: {name}"]
    else:
        transaction = candidate.get("transaction")
        reasons = _validate_operation(transaction, f"{name}.transaction")
        reasons.extend(_validate_operation_total(transaction, f"{name}.transaction"))
        reasons.extend(_validate_counts(candidate.get("result_text"), f"{name}.result_text"))
    budgets = baseline.get("budgets")
    flows = budgets.get("flows") if isinstance(budgets, dict) else None
    ceiling = flows.get("error") if isinstance(flows, dict) else None
    if not isinstance(ceiling, int) or isinstance(ceiling, bool) or ceiling < 0:
        reasons.append("missing or invalid error result ceiling")
    if reasons:
        report["incompatibilities"].extend(reasons)
        if report["status"] in {"passed", "warning"}:
            report["status"] = "failed"
    elif candidate["result_text"]["tokens"] > ceiling:
        report["budget_violations"].append(
            {
                "flow": f"{name}.result_text",
                "budget": ceiling,
                "measured": candidate["result_text"]["tokens"],
            }
        )
        if report["status"] in {"passed", "warning"}:
            report["status"] = "failed"


# Each complete SKILL.md, frontmatter included, in o200k tokens. Owner decision
# funnel-6-client-layer-spec = A (2026-11-09): armed by the skill diet.
SKILL_BODY_CEILING = 1000
SESSION_FLOW_NAMES = ("one_question_session", "twenty_turn_portal_session")


def _scale_counts(counts, multiplier):
    return {
        "bytes": counts["bytes"] * multiplier,
        "tokens": counts["tokens"] * multiplier,
    }


def _nested_get(mapping, *keys):
    current = mapping
    for key in keys:
        if not isinstance(current, dict):
            return None
        current = current.get(key)
    return current


def _is_non_negative_int(value):
    return isinstance(value, int) and not isinstance(value, bool) and value >= 0


def check_session_flows(measurement, baseline, report):
    """Compose, report, and gate whole-session model-visible token flows.

    Whole-session flows sum existing measured components (skill bodies,
    tools/list, production discovery, and canonical interaction operations)
    without altering canonical flow fingerprints or per-call budgets.
    """
    reasons = []
    skill_publish = _nested_get(
        measurement, "client_layer", "skill_bodies", "th-hud-publish"
    )
    skill_portal = _nested_get(
        measurement, "client_layer", "skill_bodies", "hud-projection"
    )
    tools_list = _nested_get(measurement, "flows", "tools_list", "model_visible")
    ask_answer = _nested_get(
        measurement, "flows", "notification_choice_wait", "model_visible"
    )
    portal_attach = _nested_get(
        measurement, "flows", "portal", "operations", "1_publish_attach", "model_visible"
    )
    portal_poll = _nested_get(
        measurement, "flows", "portal", "operations", "2_input_poll", "model_visible"
    )
    portal_ack = _nested_get(
        measurement, "flows", "portal", "operations", "3_input_ack", "model_visible"
    )
    portal_clear = _nested_get(
        measurement, "flows", "portal", "operations", "4_clear", "model_visible"
    )
    prod_discovery = _nested_get(
        baseline, "production_discovery", "new", "model_visible"
    )

    for label, counts in (
        ("measurement:client_layer.skill_bodies.th-hud-publish", skill_publish),
        ("measurement:client_layer.skill_bodies.hud-projection", skill_portal),
        ("measurement:flows.tools_list.model_visible", tools_list),
        ("measurement:flows.notification_choice_wait.model_visible", ask_answer),
        ("measurement:flows.portal.operations.1_publish_attach.model_visible", portal_attach),
        ("measurement:flows.portal.operations.2_input_poll.model_visible", portal_poll),
        ("measurement:flows.portal.operations.3_input_ack.model_visible", portal_ack),
        ("measurement:flows.portal.operations.4_clear.model_visible", portal_clear),
        ("baseline:production_discovery.new.model_visible", prod_discovery),
    ):
        reasons.extend(_validate_counts(counts, label))

    session_budgets = _nested_get(baseline, "budgets", "session_flows")
    if not isinstance(session_budgets, dict) or set(session_budgets) != set(
        SESSION_FLOW_NAMES
    ):
        reasons.append("baseline is missing budgets.session_flows")
    else:
        for name in SESSION_FLOW_NAMES:
            if not _is_non_negative_int(session_budgets.get(name)):
                reasons.append(f"invalid session flow budget: {name}")

    baseline_sessions = baseline.get("session_flows")
    if not isinstance(baseline_sessions, dict):
        reasons.append("baseline is missing session_flows")
    else:
        for name in SESSION_FLOW_NAMES:
            entry = baseline_sessions.get(name)
            if not isinstance(entry, dict):
                reasons.append(f"missing baseline session flow: {name}")
            else:
                reasons.extend(
                    _validate_counts(
                        entry.get("model_visible"),
                        f"baseline:session_flows.{name}.model_visible",
                    )
                )
                if "post_cheaper_ask_target" in entry and not _is_non_negative_int(
                    entry["post_cheaper_ask_target"]
                ):
                    reasons.append(f"invalid post_cheaper_ask_target: {name}")

    if reasons:
        report["incompatibilities"].extend(reasons)
        if report["status"] in {"passed", "warning"}:
            report["status"] = "failed"
        return

    composed = {
        "one_question_session": {
            "skill_body": dict(skill_publish),
            "tools_list": dict(tools_list),
            "discovery": dict(prod_discovery),
            "ask_answer": dict(ask_answer),
        },
        "twenty_turn_portal_session": {
            "skill_body": dict(skill_portal),
            "tools_list": dict(tools_list),
            "discovery": dict(prod_discovery),
            "portal_publishes": {**_scale_counts(portal_attach, 20), "count": 20},
            "portal_reply_polls": {**_scale_counts(portal_poll, 2), "count": 2},
            "portal_reply_acks": {**_scale_counts(portal_ack, 2), "count": 2},
            "portal_clear": {**_scale_counts(portal_clear, 1), "count": 1},
        },
    }

    session_report = {}
    new_failure = False
    new_warning = False
    for name in SESSION_FLOW_NAMES:
        components = composed[name]
        total_bytes = sum(part["bytes"] for part in components.values())
        total_tokens = sum(part["tokens"] for part in components.values())
        ceiling = session_budgets[name]
        baseline_tokens = baseline_sessions[name]["model_visible"]["tokens"]
        delta_tokens = total_tokens - baseline_tokens
        percentage_delta = (
            None
            if baseline_tokens == 0
            else round(delta_tokens * 100 / baseline_tokens, 6)
        )
        summary = {
            "components": components,
            "model_visible": {"bytes": total_bytes, "tokens": total_tokens},
            "baseline_tokens": baseline_tokens,
            "delta_tokens": delta_tokens,
            "budget": ceiling,
            "headroom_tokens": ceiling - total_tokens,
        }
        target = baseline_sessions[name].get("post_cheaper_ask_target")
        if _is_non_negative_int(target):
            summary["post_cheaper_ask_target"] = target
        session_report[name] = summary

        if total_tokens > ceiling:
            report["budget_violations"].append(
                {
                    "flow": f"session_flows.{name}",
                    "budget": ceiling,
                    "measured": total_tokens,
                }
            )
            new_failure = True

        diff_entry = {
            "path": f"session_flows.{name}.model_visible.tokens",
            "baseline": baseline_tokens,
            "measured": total_tokens,
            "absolute_delta": delta_tokens,
            "percentage_delta": percentage_delta,
        }
        if total_tokens * 100 > baseline_tokens * 105:
            report["regressions"].append(diff_entry)
            new_failure = True
        elif total_tokens > baseline_tokens:
            report["warnings"].append(diff_entry)
            new_warning = True
        elif total_tokens < baseline_tokens:
            report["improvements"].append(diff_entry)

    report["session_flows"] = session_report
    if new_failure and report["status"] in {"passed", "warning"}:
        report["status"] = "failed"
    elif new_warning and report["status"] == "passed":
        report["status"] = "warning"


def report_client_layer(measurement, report):
    """Check teaching costs against the skill-body ceiling; report model calls.

    These are additional measurements, not canonical MCP payloads: existing
    baseline fingerprints, comparison metrics and budgets remain unchanged.
    Missing/malformed measurement evidence still fails closed.
    """
    client = measurement.get("client_layer")
    if not isinstance(client, dict):
        reasons = ["missing client_layer measurements"]
    else:
        reasons = []
        skills = client.get("skill_bodies")
        if not isinstance(skills, dict) or set(skills) != {
            "th-hud-publish", "hud-projection"
        }:
            reasons.append("client_layer needs both skill bodies")
        else:
            for name, counts in sorted(skills.items()):
                invalid = _validate_counts(counts, f"client_layer.skill_bodies.{name}")
                reasons.extend(invalid)
                if not invalid and counts["tokens"] > SKILL_BODY_CEILING:
                    reasons.append(
                        f"skill body {name} is {counts['tokens']} tokens, over the "
                        f"{SKILL_BODY_CEILING}-token ceiling: move detail to references/"
                    )
        turns = client.get("model_turns")
        flows = measurement.get("flows")
        if not isinstance(turns, dict) or not isinstance(flows, dict) or set(turns) != set(flows):
            reasons.append("client_layer model_turns must cover every canonical flow")
        else:
            for name, value in sorted(turns.items()):
                if not isinstance(value, int) or isinstance(value, bool) or value < 0:
                    reasons.append(f"invalid model tool-call count: {name}")
    if reasons:
        report["incompatibilities"].extend(reasons)
        if report["status"] in {"passed", "warning"}:
            report["status"] = "failed"
    else:
        report["client_layer"] = {
            "skill_body_ceiling": SKILL_BODY_CEILING,
            "skill_bodies": skills,
            "model_turns": turns,
        }


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--measurement", required=True, type=pathlib.Path)
    parser.add_argument("--baseline", required=True, type=pathlib.Path)
    parser.add_argument("--output", required=True, type=pathlib.Path)
    args = parser.parse_args()

    measurement = json.loads(args.measurement.read_text(encoding="utf-8"))
    baseline = json.loads(args.baseline.read_text(encoding="utf-8"))
    report = compare(measurement, baseline)
    check_notification_error_result(measurement, baseline, report)
    report_client_layer(measurement, report)
    check_session_flows(measurement, baseline, report)
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(json.dumps(report, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    print(json.dumps(report, indent=2, sort_keys=True))
    return 0 if report["status"] in {"passed", "warning"} else 1


if __name__ == "__main__":
    sys.exit(main())
