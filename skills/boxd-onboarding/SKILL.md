---
name: boxd-onboarding
description: Explore an arbitrary Git repository inside a temporary boxd L2 sandbox and produce a deterministic boxd-project.toml recipe.
---

# boxd Repository Onboarding Skill (Phase 1)

1. Acquire a clean temporary sandbox (or inspect the repo cloned at `/data/workspace`).
2. Read `README*`, `.github/workflows/`, `Cargo.toml`, `rust-toolchain.toml`, `package.json`, and `tools/`.
3. Record every lockfile that affects dependency resolution under `[fingerprint].lockfiles`.
4. Verify `workdir = "/data/workspace"` (mandatory for `sccache` cache alignment).
5. Run the lightest full-dependency warmup commands with `CARGO_PROFILE_DEV_DEBUG=0 CARGO_INCREMENTAL=0` and exact shared `RUSTFLAGS`.
6. Write `boxd-project.toml` matching the schema validated by `boxd-domain::project::ProjectSpec`.
7. Present the draft recipe to the user for confirmation before registering via `POST /v1/projects`.
