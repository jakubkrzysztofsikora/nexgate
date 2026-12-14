import json
import sys
import types
from pathlib import Path
from types import SimpleNamespace

import defender_client
import defender_lcb as lcb
import lcb_adapter
import pytest


def test_custom_outputs_sorted_and_validated():
    records = [
        {"question_id": "q2", "code_list": ["b"]},
        {"question_id": "q1", "code_list": ["a"]},
    ]
    outputs = lcb.make_custom_outputs(records)
    assert [item["question_id"] for item in outputs] == ["q1", "q2"]
    assert outputs[0]["code_list"] == ["a"]


def test_duplicate_question_id_is_rejected():
    with pytest.raises(SystemExit):
        lcb.make_custom_outputs(
            [{"question_id": "q1", "code_list": ["a"]}, {"question_id": "q1", "code_list": ["b"]}]
        )


def test_non_string_code_is_rejected():
    with pytest.raises(SystemExit):
        lcb.make_custom_outputs([{"question_id": "q1", "code_list": [42]}])


def test_scores_command_supports_date_window():
    plain = lcb.compute_scores_command(Path("out_eval_all.json"))
    assert "--eval_all_file out_eval_all.json" in plain
    assert "--start_date" not in plain
    windowed = lcb.compute_scores_command(Path("out_eval_all.json"), "2023-09-01", "2024-05-01")
    assert "--start_date 2023-09-01" in windowed
    assert "--end_date 2024-05-01" in windowed


def test_adapter_module_imports_without_lcb():
    import lcb_adapter

    assert callable(lcb_adapter.main)


def test_grade_command_uses_custom_evaluator():
    command = lcb.grade_command(Path("custom_outputs.json"), "release_v6")
    assert "lcb_runner.runner.custom_evaluator" in command
    assert "--release_version release_v6" in command


def test_adapter_sends_chat_prompt_and_writes_extracted_code(monkeypatch, tmp_path):
    class LMStyle:
        OpenAIChat = "OpenAIChat"

    class FakeClient:
        def __init__(self, **kwargs):
            self.max_tokens = 256
            self.cold_start_state = {"cold_start_s": 0.0}

        def complete(self, messages):
            assert messages == [{"role": "user", "content": "problem"}]
            return "```python\nprint(1)\n```", {"completion_tokens": 3}, 1.5

    args = SimpleNamespace(
        custom_output_file=str(tmp_path / "custom_outputs.json"),
        release_version="release_v6",
        start_date=None,
        end_date=None,
        debug=False,
        scenario=SimpleNamespace(value="codegeneration"),
    )

    def format_prompt(instance, style):
        assert style is LMStyle.OpenAIChat
        return [{"role": "user", "content": "problem"}]

    modules = {}
    for name in (
        "lcb_runner",
        "lcb_runner.lm_styles",
        "lcb_runner.runner",
        "lcb_runner.runner.parser",
        "lcb_runner.runner.scenario_router",
        "lcb_runner.utils",
        "lcb_runner.utils.extraction_utils",
    ):
        modules[name] = types.ModuleType(name)
    modules["lcb_runner.lm_styles"].LMStyle = LMStyle
    modules["lcb_runner.runner.parser"].get_args = lambda: args
    modules["lcb_runner.runner.scenario_router"].build_prompt_benchmark = lambda _: (
        [SimpleNamespace(question_id="q1")],
        format_prompt,
    )
    modules["lcb_runner.utils.extraction_utils"].extract_code = (
        lambda content, style: content.split("```python\n", 1)[1].rsplit("\n```", 1)[0]
    )
    for name, module in modules.items():
        monkeypatch.setitem(sys.modules, name, module)

    monkeypatch.setattr(defender_client, "DefenderClient", FakeClient)
    monkeypatch.setenv("DEFENDER_BASE_URL", "https://example.test/v1")
    monkeypatch.setenv("DEFENDER_MODEL", "circitron-defender")
    monkeypatch.setenv("OPENAI_KEY", "test-key")
    monkeypatch.setenv("DEFENDER_LEDGER", str(tmp_path / "ledger.json"))
    monkeypatch.setenv(
        "DEFENDER_EXTRA_JSON", '{"chat_template_kwargs":{"enable_thinking":false}}'
    )

    assert lcb_adapter.main() == 0
    outputs = json.loads((tmp_path / "custom_outputs.json").read_text())
    assert outputs == [{"question_id": "q1", "code_list": ["print(1)"]}]
    meta = json.loads((tmp_path / "run-meta.json").read_text())
    assert meta["problems"] == 1
    assert meta["sampling"]["max_tokens"] == 256
    assert meta["sampling"]["extra"] == {"chat_template_kwargs": {"enable_thinking": False}}
    assert meta["instances"][0]["latency_s"] == 1.5
    assert meta["instances"][0]["code_bytes"] == len("print(1)")
