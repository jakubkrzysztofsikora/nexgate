# Dependency Policy

The Rust runtime gateway is pinned through `Cargo.lock`. Legacy Python runtime
and development tools remain pinned in `uv.lock`. Changes to either graph require
a review of each dependency's license, purpose, integrity, and current
maintenance status. Forgejo CI audits the locked Rust graph with `cargo audit`.

Before adding any direct or transitive dependency:

1. Confirm it is necessary and document the reason in the pull request.
2. Confirm its license is compatible with the MIT license.
3. Pin it through the lockfile and run `make validate`.
4. Regenerate and review the release SBOM with `make release-audit`.
5. Do not add dependencies that transmit prompts, credentials, telemetry, or
   operator configuration without explicit opt-in and documentation.

Dependency updates follow the same review. Vulnerable dependencies receive a
prioritized security update; a release may be delayed while the owner gate is
resolved.
