"""Fail-closed error types for the harness control plane."""

from __future__ import annotations


class HarnessError(Exception):
    """Base class for every refusal raised by the harness."""

    code = "harness_error"
    status = 400


class AuthError(HarnessError):
    code = "auth_error"
    status = 401


class PolicyError(HarnessError):
    code = "policy_error"
    status = 403


class RateLimited(HarnessError):
    code = "rate_limited"
    status = 429


class LedgerError(HarnessError):
    code = "ledger_error"
    status = 409


class SandboxError(HarnessError):
    code = "sandbox_error"
    status = 400


class SandboxUnavailable(SandboxError):
    code = "sandbox_unavailable"
    status = 503


class EgressError(HarnessError):
    code = "egress_error"
    status = 400


class ConfigError(HarnessError):
    code = "config_error"
    status = 500
