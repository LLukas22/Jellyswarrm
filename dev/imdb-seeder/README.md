# Optional IMDb Top-Titles Seeder (Opt-In)

An **optional, opt-in** local test setup for exercising Jellyswarrm against multiple
Jellyfin instances populated with the **top IMDb movies and TV series** (ranked by
vote count & rating) using zero-byte `.disc` placeholders and local XML NFOs — no real
media files required.

This does not affect the default `just setup` development stack.

## Requirements

- Python 3.12+ and [uv](https://docs.astral.sh/uv/)
- Docker with Compose v2

## Quick start

From the repository root:

```bash
# Download IMDb datasets, generate top 1,000 movies & top 1,000 series across 3 servers,
# provision & scan Jellyfin, and export Jellyswarrm config:
just imdb-create

# Start Jellyswarrm connected to the IMDb cluster (benchmark / benchmark-local-only):
just imdb-proxy
```

To let Jellyfin fetch real posters, backdrops, and plot summaries from TMDb/remote
providers, pass `--fetch-remote-metadata` (or set `fetch_remote_metadata = true` in
[`config.toml`](config.toml)):

```bash
uv --directory dev/imdb-seeder run imdb-seeder create --fetch-remote-metadata
```

Override defaults with CLI flags (`--instances`, `--max-movies`, `--max-series`,
`--max-episodes`, `--overlap`, `--partial-series-overlap`, `--data-dir`) or by editing
[`config.toml`](config.toml).

## Cleanup

```bash
just imdb-stop
just imdb-destroy
```

All generated datasets, `.disc`/NFO trees, and container state stay under
`dev/imdb-seeder/data/` and are ignored by Git.
