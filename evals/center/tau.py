"""τ-bench 2.0 text adapter, run only inside a single-trial subprocess."""

import json
from unittest.mock import patch

from .benchmarks import tau_cases

ROLES = {
    "user_simulator_response": "simulator",
    "communicate_info_eval": "judge",
    "nl_assertions_eval": "assertion",
}


def run_tau(job, host):
    from tau2.data_model.message import AssistantMessage, ToolCall
    from tau2.data_model.simulation import TextRunConfig
    from tau2.multilingual.runtime import pin_language_artifacts
    from tau2.runner import run_single_task
    from tau2.runner.helpers import select_run_tasks
    from tau2.utils import llm_utils

    if job["case_id"] not in tau_cases():
        raise ValueError("unregistered_tau_case")
    domain, tid = job["case_id"].split("-", 1)
    official = job["spec"]["profile"] == "official"
    config = TextRunConfig(
        domain=domain,
        language="en",
        task_ids=[tid],
        num_trials=1,
        llm_agent=host.model,
        llm_user="openai/gpt-5.5" if official else host.model,
        llm_args_user={"reasoning_effort": "low"} if official else {},
    )
    tasks = select_run_tasks(config, pin_language_artifacts(config))
    if len(tasks) != 1 or tasks[0].id != tid:
        raise ValueError("tau_task_missing")

    def generate(model, messages, tools=None, tool_choice=None, call_name=None, **kwargs):
        if host.cancelled():
            raise RuntimeError("cancelled")
        history = llm_utils.to_litellm_messages(messages)
        schemas = [t.openai_schema for t in tools or []]
        if call_name == "agent_response":
            msg = host.action(history, schemas)
        else:
            role = ROLES[call_name]
            expected = "gpt-5.4-mini-2026-03-17" if role == "assertion" else "gpt-5.5"
            if official and (
                model.split("/")[-1] != expected or kwargs.get("reasoning_effort") != "low"
            ):
                raise ValueError("tau_official_configuration_mismatch")
            body = {"model": expected if official else host.model, "messages": history}
            if schemas:
                body.update(tools=schemas, tool_choice=tool_choice or "auto")
            msg = host.complete(body, role)["choices"][0]["message"]
            host.step("user" if role == "simulator" else "system", role)
        actions = [
            ToolCall(
                id=call["id"],
                name=call["function"]["name"],
                arguments=json.loads(call["function"]["arguments"]),
            )
            for call in msg.get("tool_calls") or []
        ]
        return AssistantMessage(
            role="assistant", content=msg.get("content"), tool_calls=actions or None, cost=0.0
        )

    # Keep the published simulator, tool environment, structured reply validation
    # and reward basis. Intercept only the provider boundary inside this process.
    with patch.object(llm_utils, "_generate_once", generate):
        result = run_single_task(config, tasks[0], seed=42 + job["attempt"] - 1)
    if result.reward_info is None:
        raise RuntimeError("missing_reward")
    info = result.reward_info
    reward = info.reward
    # The upstream reward is authoritative. Reference actions are diagnostic
    # only (e.g., a different read sequence may reach the same DB state).
    summary = {
        "reward_basis": [b.value for b in info.reward_basis or []],
        "breakdown": {k.value: v for k, v in (info.reward_breakdown or {}).items()},
        "db_match": info.db_check.db_match if info.db_check else None,
        "unmatched_reference": [c.action.name for c in info.action_checks or [] if not c.action_match],
        "failed_environment": [
            c.env_assertion.func_name for c in info.env_assertions or [] if not c.met
        ],
        "communication": [c.met for c in info.communicate_checks or []],
        "assertions": [c.met for c in info.nl_assertions or []],
    }
    return {"reward": reward == 1}, {
        "evaluation": json.dumps(summary, sort_keys=True),
        "reward": str(reward),
        "termination": str(result.termination_reason),
        "profile": job["spec"]["profile"],
        "frame": "text-v1 / en / subset",
    }
