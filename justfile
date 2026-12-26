set shell := ["bash", "-uc"]

compose := "docker compose --file dev/docker-compose.yml --profile seerr"

# List the available local development commands.
default:
    @just --list

# Build and stage the embedded web client (requires Node.js and the UI submodule).
ui:
    bash scripts/build-ui.sh

# Audit dependencies (requires cargo-deny); abandoned dependencies warn.
audit:
    cargo deny --locked check --warn unmaintained

# Verify that Docker and Docker Compose are usable.
doctor:
    @command -v docker >/dev/null || { printf 'Docker is required.\n' >&2; exit 1; }
    @docker compose version >/dev/null || { printf 'Docker Compose v2 is required.\n' >&2; exit 1; }
    @docker info >/dev/null || { printf 'The Docker daemon is not available.\n' >&2; exit 1; }
    @printf 'Docker is ready.\n'

# Fetch LFS media and start the Jellyfin, Caddy, and Seerr development services.
setup: media up

# Start the complete development stack and wait until it is ready.
up: doctor
    {{compose}} up --detach --remove-orphans --wait --wait-timeout 1800 caddy seerr
    @just urls

# Rerun all initializers without resetting state; respects JELLYFIN_LIBRARY_COUNT.
seed-libraries: doctor
    @for service in jellyfin-movies-init jellyfin-tvshows-init jellyfin-music-init jellyfin-movies-2-init jellyfin-tvshows-2-init jellyfin-music-2-init; do {{compose}} run --rm "$service" || exit 1; done

# Stop and remove the development containers while preserving all data.
down:
    {{compose}} down --remove-orphans

# Stop the development containers without removing them.
stop:
    {{compose}} stop

# Restart the complete development stack.
restart:
    just down
    just up

# Fetch the compact media fixtures tracked by Git LFS.
media:
    @command -v git-lfs >/dev/null || { printf 'Git LFS is required.\n' >&2; exit 1; }
    git lfs pull --include="dev/media/**"

# Pull the latest images used by the development stack.
pull: doctor
    {{compose}} pull

# Show container and health status.
status:
    {{compose}} ps --all

# Follow logs for the entire development stack.
logs:
    {{compose}} logs --follow --tail 100

# Follow logs for one Compose service, for example: just log jellyfin-movies-2
log service:
    {{compose}} logs --follow --tail 100 {{service}}

# Validate the Compose file and Python initializer.
check: doctor
    {{compose}} config --quiet
    docker compose --file dev/docker-compose.yml --file dev/docker-compose.integration.yml config --quiet
    @docker run --rm --volume "$PWD/dev/scripts:/scripts:ro" ghcr.io/astral-sh/uv:python3.12-alpine python -c 'from pathlib import Path; [compile(path.read_text(), str(path), "exec") for path in Path("/scripts").glob("*.py")]'
    @printf 'Development configuration is valid.\n'

# Run client HTTP contracts against the in-process proxy and isolated mock backends.
http-test:
    cargo test --locked --package jellyswarrm-proxy --lib http_tests

# Run configuration-dependent HTTP contracts with separate backend libraries.
http-test-normal:
    cargo test --locked --package jellyswarrm-proxy --lib normal_servers

# Run configuration-dependent HTTP contracts with merged libraries and deduplicated media.
http-test-merged:
    cargo test --locked --package jellyswarrm-proxy --lib merged_libraries

# Refresh the client call-site inventory after installing the UI dependencies.
http-routes-update:
    node scripts/scan-client-routes.cjs --write

# Verify the committed inventory matches the current web client and SDK.
http-routes-check:
    node scripts/scan-client-routes.cjs --check

# Run the Docker-backed server integration test in an isolated Compose project.
integration-test: doctor media
    cargo test --locked --package jellyswarrm-proxy --test server_integration -- --ignored --nocapture --test-threads=1

# Opt-in browser test: requires Chrome and a built embedded Jellyfin Web UI.
browser-integration-test: doctor media
    cargo test --locked --package jellyswarrm-proxy --features browser-tests --test server_integration browser:: -- --ignored --nocapture --test-threads=1

# Build the shared image used by both isolated browser containers.
browser-image: doctor
    docker build --tag jellyswarrm-browser-tests:1.64.0 dev/browser

# Linux/CI: browsers and backends in Docker, Rust test runner on the host.
browser-integration-test-docker: browser-image media
    JELLYSWARRM_BROWSER_CONTAINERS=1 cargo test --locked --package jellyswarrm-proxy --features browser-tests --test server_integration browser:: -- --ignored --nocapture --test-threads=1

# Remove only Jellyfin configuration/cache, then recreate the stack.
reset:
    {{compose}} down --remove-orphans
    rm --recursive --force "dev/data/jellyfin-movies" "dev/data/jellyfin-tvshows" "dev/data/jellyfin-music" "dev/data/jellyfin-movies-2" "dev/data/jellyfin-tvshows-2" "dev/data/jellyfin-music-2"
    just up

# Print direct server URLs and development entry points.
urls:
    @printf '%-12s %s\n' 'Movies 1' 'http://localhost:8096' 'Shows 1' 'http://localhost:8097' 'Music 1' 'http://localhost:8098' 'Movies 2' 'http://localhost:8099' 'Shows 2' 'http://localhost:8100' 'Music 2' 'http://localhost:8101' 'Caddy' 'http://localhost:8000' 'Seerr' 'http://localhost:5055' 'Proxy target' 'http://host.docker.internal:3000'

# --- IMDb dummy-media multi-instance seeder (tools/jellyfin-seeder) ---
# Override storage location (e.g. a larger Btrfs disk) with SEEDER_DATA_DIR=/mnt/1tb/jellyfin-seeder

seeder_dir := env("SEEDER_DATA_DIR", justfile_directory() / "tools/jellyfin-seeder/data")

# Estimate host resources and run preflight checks (profiles: smoke, small, medium, large, extreme, full).
seeder-plan profile="smoke":
    uv --directory tools/jellyfin-seeder run seeder plan --profile {{profile}} --data-dir "{{seeder_dir}}"

# Download and cache the official IMDb datasets.
seeder-download:
    uv --directory tools/jellyfin-seeder run seeder download --data-dir "{{seeder_dir}}"

# Process IMDb datasets, partition across servers, generate dummy media/NFOs and Compose file.
seeder-generate profile="smoke":
    uv --directory tools/jellyfin-seeder run seeder generate --profile {{profile}} --data-dir "{{seeder_dir}}"

# Provision and scan all generated Jellyfin instances (bounded concurrency, resumable).
seeder-provision profile="smoke": doctor
    uv --directory tools/jellyfin-seeder run seeder provision --profile {{profile}} --data-dir "{{seeder_dir}}"

# Run the full end-to-end IMDb seeder workflow (download -> generate -> provision -> validate -> export).
seeder-create profile="smoke": doctor
    uv --directory tools/jellyfin-seeder run seeder create --profile {{profile}} --data-dir "{{seeder_dir}}"

# Start or stop all generated IMDb seeder Jellyfin instances.
seeder-start profile="smoke": doctor
    uv --directory tools/jellyfin-seeder run seeder start --profile {{profile}} --data-dir "{{seeder_dir}}"

seeder-stop profile="smoke":
    uv --directory tools/jellyfin-seeder run seeder stop --profile {{profile}} --data-dir "{{seeder_dir}}"

# Validate all seeded Jellyfin libraries against the SQLite manifest.
seeder-validate profile="smoke":
    uv --directory tools/jellyfin-seeder run seeder validate --profile {{profile}} --data-dir "{{seeder_dir}}"

# Run Jellyfin (and optional Jellyswarrm) benchmarks and export JSON + CSV results.
seeder-benchmark jellyswarrm_url="http://127.0.0.1:3000" profile="smoke":
    uv --directory tools/jellyfin-seeder run seeder benchmark --profile {{profile}} --data-dir "{{seeder_dir}}" --jellyswarrm-url "{{jellyswarrm_url}}"

# Show IMDb seeder provisioning, validation, and container status.
seeder-status profile="smoke":
    uv --directory tools/jellyfin-seeder run seeder status --profile {{profile}} --data-dir "{{seeder_dir}}"

# Export servers.json, jellyswarrm.toml, and jellyswarrm.dev.toml for connecting Jellyswarrm.
seeder-export profile="smoke":
    uv --directory tools/jellyfin-seeder run seeder export --profile {{profile}} --data-dir "{{seeder_dir}}"

# Start Jellyswarrm (debug build: auto-creates debug_user + maps all seeded servers).
seeder-proxy:
    JELLYSWARRM_DATA_DIR="{{seeder_dir}}/export" cargo run --package jellyswarrm-proxy

# Start Jellyswarrm (release build for benchmarking; log in at http://localhost:3000 with benchmark/benchmark-local-only).
seeder-proxy-release:
    JELLYSWARRM_DATA_DIR="{{seeder_dir}}/export" cargo run --release --package jellyswarrm-proxy

# Run the IMDb seeder test suite.
seeder-test:
    uv --directory tools/jellyfin-seeder run pytest

# Stop containers and remove all generated IMDb seeder data.
seeder-destroy profile="smoke":
    uv --directory tools/jellyfin-seeder run seeder destroy --profile {{profile}} --data-dir "{{seeder_dir}}" --confirm
