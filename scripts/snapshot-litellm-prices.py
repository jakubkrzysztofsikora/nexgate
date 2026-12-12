#!/usr/bin/env python3
"""Resolve per-token prices for LiteLLM model strings with LiteLLM's own cost model.

Run inside the LiteLLM container; reads a JSON list on stdin and writes a JSON
object keyed by model string on stdout:

    docker exec -i <container> python - < models.json > prices.json

Each input item: {"model": "<litellm model string>", "input_cost_per_token": x|null,
"output_cost_per_token": y|null}. Explicit deployment costs win; otherwise the
cost comes from litellm.cost_per_token for one prompt and one completion token.
"""

import json
import sys

import litellm


def main() -> None:
    items = json.load(sys.stdin)
    prices = {}
    for item in items:
        model = item["model"]
        explicit_input = item.get("input_cost_per_token")
        explicit_output = item.get("output_cost_per_token")
        if explicit_input is not None or explicit_output is not None:
            prices[model] = {
                "input": float(explicit_input or 0.0),
                "output": float(explicit_output or 0.0),
            }
            continue
        try:
            prompt_cost, completion_cost = litellm.cost_per_token(
                model=model, prompt_tokens=1, completion_tokens=1
            )
            prices[model] = {
                "input": float(prompt_cost),
                "output": float(completion_cost),
            }
        except Exception:
            prices[model] = {"input": 0.0, "output": 0.0}
    json.dump(prices, sys.stdout, indent=1, sort_keys=True)


if __name__ == "__main__":
    main()
