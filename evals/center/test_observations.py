import json
import unittest

from .observations import Observations


class ObservationTests(unittest.TestCase):
    def test_repeated_submission_no_arguments_or_call_id(self):
        obs = Observations()
        body = {"tools": [{"function": {"name": "eval_test"}}]}
        for i in (1, 2):
            obs.add(
                "agent",
                body,
                {
                    "finish_reason": "tool_calls",
                    "message": {
                        "tool_calls": [
                            {
                                "id": f"sensitive-id-{i}",
                                "function": {
                                    "name": "eval_test",
                                    "arguments": '{"text":"private"}',
                                },
                            },
                        ]
                    },
                },
            )
        obs.add(
            "agent",
            body,
            {"message": {"content": "eval_test(private)"}, "finish_reason": "stop"},
        )
        self.assertNotIn("same_as_previous", obs.events[0])
        self.assertTrue(obs.events[1]["same_as_previous"])
        self.assertTrue(obs.events[2]["tool_name_in_text"])
        self.assertNotIn("private", json.dumps(obs.events))
        self.assertNotIn("sensitive-id", json.dumps(obs.events))

    def test_incomplete_output_is_not_an_execution(self):
        obs = Observations()
        obs.add(
            "agent",
            {},
            {
                "finish_reason": "length",
                "message": {
                    "tool_calls": [
                        {"function": {"name": "private", "arguments": '{"x"'}}
                    ]
                },
            },
        )
        obs.add("simulator", {}, {"message": {"content": "private"}})
        claim = {
            "id": "123",
            "agent_id": "pi",
            "spec": {
                "model": "mock",
                "versions": {"pi": "1"},
                "protocol_version": "test",
            },
        }
        result = {"status": "fail", "reason": "timeout"}
        obs.attach(result, claim)
        trace = result["trajectory"]
        self.assertEqual(trace["agent"]["name"], "pi")
        self.assertEqual(trace["extra"]["record_source"], "meter_only")
        self.assertEqual(trace["extra"]["requests"][0]["finish"], "length")
        self.assertNotIn("private", json.dumps(trace))
        self.assertTrue(all("tool_calls" not in step for step in trace["steps"]))
