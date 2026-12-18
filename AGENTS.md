# Jellyswarrm

Jellyswarrm is a thin, high-performance proxy between Jellyfin clients and multiple backend servers, presenting them as one virtual server. Leave media hosting and transcoding to Jellyfin. Preserve API compatibility and correct backend routing with as little overhead as possible.

## Engineering principles

- **Performance is a core requirement.** Minimize latency, CPU, memory, bandwidth, and upstream requests. Avoid unnecessary buffering, allocations, serialization, and blocking I/O. Prefer direct streaming where supported by the configured delivery mode. Measure performance-sensitive changes and avoid regressions.
- **No feature creep.** Implement only what was requested. Keep the diff focused; do not make unrelated changes.
- **No duct-tape fixes.** Understand the root cause and fix it in the appropriate layer. Do not add workarounds, special cases, or parallel implementations to avoid fixing the underlying design.
- **Reuse before writing.** Search for existing services, types, helpers, and workflows. Extend existing constructs where appropriate. Extract genuinely shared logic instead of duplicating it, but avoid speculative abstractions.
- **Keep it simple.** New code should be concise, idiomatic Rust with clear ownership, typed errors, and minimal dependencies. Avoid unnecessary traits, wrappers, clones, and indirection. Comment only when the reasoning is not obvious.

## Architecture

Read [ARCHITECTURE.md](crates/jellyswarrm-proxy/ARCHITECTURE.md) and [DATA_FLOW.md](crates/jellyswarrm-proxy/DATA_FLOW.md) before modifying the proxy.

- Keep HTTP and UI adapters thin; application workflows coordinate operations, feature services own state and business rules.
- Respect existing module boundaries and dependency directions. Reuse shared request, authorization, translation, and upstream delivery logic.
- Preserve authorization, virtual IDs, media ownership, catalog consistency, and streaming modes. Consider multi-server configurations, different clients, and existing installations.
- If a change requires deviating from the architecture, explain why before implementing it.

## Verification

- Use the pinned Rust toolchain. Run formatting, Clippy, and relevant tests before handing off changes.
- Add focused regression tests for meaningful bugs; reuse existing fixtures and test helpers.
- See [justfile](justfile) and [dev/README.md](dev/README.md) for HTTP, integration, and browser testing. Never use production data for tests.
- Update existing documentation when behavior or architecture changes.

## Pull requests

- Keep PRs focused and describe the problem, solution, and verification.
- **Every PR with UI changes must include BEFORE and AFTER screenshots directly in the PR description.** Capture the same affected views and states; do not commit screenshots to the repository.
- Do not commit, push, or open a PR unless requested.
