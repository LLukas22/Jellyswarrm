# Jellyfin IMDb Test Environment Seeder

Automated, reproducible local test environment seeder that builds a multi-instance
Jellyfin cluster backed by the official IMDb datasets and zero-byte `.disc` placeholder
files (no real media or FFmpeg required by default), with live Rich progress bars and
a provisioning TUI, then exports a ready-to-use Jellyswarrm configuration.

## Requirements

- Python 3.12+ and [uv](https://docs.astral.sh/uv/)
- Docker with Compose v2
- FFmpeg (only if you opt into `media.mode = "hardlink"`)

## Quick start

From this directory (`tools/jellyfin-seeder/`):

```bash
# 1. Inspect host capacity and resource estimates for the smoke profile (3 servers, ~3k items)
uv run seeder plan --profile smoke

# 2. Download IMDb datasets, generate hardlinked dummy media + NFOs, provision & scan Jellyfin,
#    validate libraries, and export Jellyswarrm configuration:
uv run seeder create --profile smoke
```

Or run the same workflow from the repository root with `just` (defaults to the `full`
50-server IMDb profile; pass `smoke`, `small`, `medium`, `large`, `extreme`, or `full`,
and optionally set `SEEDER_DATA_DIR` to place data on another disk):

```bash
# Example: full IMDb catalogue split across 50 local Jellyfin servers
just seeder-plan full
just seeder-create full

# Start Jellyswarrm (release build) preconfigured with all 50 servers:
just seeder-proxy

# Run benchmarks against both Jellyfin and Jellyswarrm:
just seeder-benchmark
```

To store generated data on another mount (for example `/mnt/1tb/jellyfin-seeder`):

```bash
SEEDER_DATA_DIR=/mnt/1tb/jellyfin-seeder just seeder-create full
SEEDER_DATA_DIR=/mnt/1tb/jellyfin-seeder just seeder-proxy
```

Log in with the configured credentials (`benchmark` / `benchmark-local-only` by default).

## Benchmark profiles

| Profile | Instances | Target media copies |
|---|---:|---:|
| `smoke` | 3 | ~3,000 |
| `small` | 3 | ~30,000 |
| `medium` | 5 | ~250,000 |
| `large` | 10 | ~1,000,000 |
| `extreme` | 20 | ~5,000,000 |
| `full` | 50 | Entire selected IMDb catalogue + overlap |

You can override profile defaults with CLI flags (`--instances`, `--overlap`, `--seed`,
`--partial-series-overlap`, `--data-dir`) or by editing `config.toml`.

## Commands

```bash
uv run seeder download [--force]                # Download & cache official IMDb datasets
uv run seeder plan [--profile smoke]            # Preflight checks & resource estimates
uv run seeder generate [--profile smoke]        # Process IMDb, partition, create media/NFOs/Compose
uv run seeder provision [--force]               # Start, configure, and scan Jellyfin instances
uv run seeder start                             # Start all generated Jellyfin containers
uv run seeder stop                              # Stop all generated Jellyfin containers
uv run seeder validate                          # Validate Jellyfin API contents vs manifest.sqlite
uv run seeder benchmark [--jellyswarrm-url URL] # Collect latency/throughput/memory metrics (JSON+CSV)
uv run seeder export                            # Export servers.json & jellyswarrm.dev.toml
uv run seeder create [--profile smoke]          # Run full end-to-end workflow
uv run seeder status                            # Show manifest & container status
uv run seeder snapshot --output snap.tar.gz     # Stop containers & snapshot SQLite/config state
uv run seeder restore --input snap.tar.gz       # Restore a snapshot archive
uv run seeder destroy --confirm                 # Stop containers & remove generated data
```

## Notes

- All generated datasets, dummy media, SQLite manifests, and container volumes live under
  `data/` and are ignored by Git.
- Default credentials (`benchmark` / `benchmark-local-only`) are for isolated local testing only.
- To test Jellyswarrm's incomplete-series merging, pass `--partial-series-overlap` (or set
  `partial_series_overlap = true` in `config.toml`).
- To let Jellyfin fetch real posters, backdrops, and plot summaries from TMDb/remote
  providers (recommended for `smoke`/`small` profiles only), pass `--fetch-remote-metadata`
  (or set `fetch_remote_metadata = true` under `[jellyfin]` in `config.toml`).
