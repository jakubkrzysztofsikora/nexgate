import defender_gate as gate


def comparison(delta_pp=0.0, ci=(-1.0, 1.0), p2p=(0.10, 0.10), empty=(0.0, 0.0), timeout=(0.0, 0.0)):
    return {
        "baseline": {
            "p2p_regression_rate": p2p[0],
            "empty_patch_rate": empty[0],
            "timeout_rate": timeout[0],
        },
        "candidate": {
            "p2p_regression_rate": p2p[1],
            "empty_patch_rate": empty[1],
            "timeout_rate": timeout[1],
        },
        "delta_pp": delta_pp,
        "delta_ci95_pp": list(ci),
        "paired_instances": 100,
    }


def test_passes_when_nothing_regressed():
    verdict = gate.decide(comparison())
    assert verdict["passed"] is True
    assert verdict["reasons"] == []


def test_blocks_on_p2p_regression():
    verdict = gate.decide(comparison(p2p=(0.10, 0.11)))
    assert verdict["passed"] is False
    assert any("p2p" in reason for reason in verdict["reasons"])


def test_blocks_on_empty_patch_drift():
    verdict = gate.decide(comparison(empty=(0.0, 0.01)))
    assert verdict["passed"] is False
    assert any("empty" in reason for reason in verdict["reasons"])


def test_blocks_on_timeout_drift():
    verdict = gate.decide(comparison(timeout=(0.0, 0.02)))
    assert verdict["passed"] is False
    assert any("timeout" in reason for reason in verdict["reasons"])


def test_blocks_when_delta_lower_bound_below_floor():
    verdict = gate.decide(comparison(ci=(-2.0, 1.0)), min_delta_pp=-1.0)
    assert verdict["passed"] is False
    assert any("lower bound" in reason for reason in verdict["reasons"])


def test_floor_is_configurable():
    verdict = gate.decide(comparison(ci=(-2.0, 1.0)), min_delta_pp=-3.0)
    assert verdict["passed"] is True
