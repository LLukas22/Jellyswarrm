<h1 align="center">Jellyswarrm</h1>

<h3 align="center">Many servers. Single experience.</h3>

<p align="center">
<img alt="Logo Banner" src="./media/banner.svg"/>
<br/>
<br/>
<a href="https://www.gnu.org/licenses/old-licenses/gpl-2.0.html">
<img alt="GPL v2 License" src="https://img.shields.io/badge/License-GPL_v2-blue.svg"/>
</a>
<a href="https://github.com/LLukas22/Jellyswarrm/releases">
<img alt="Current Release" src="https://img.shields.io/github/release/LLukas22/Jellyswarrm.svg"/>
</a>
</p>

Jellyswarrm is a reverse proxy that combines several Jellyfin servers into one. Connect your own servers and those of your friends, and your Jellyfin apps see a single server with one login and one set of libraries.

<p align="center">
  <img src="./media/home.webp" alt="Jellyfin home screen with the merged libraries of three servers" width="90%">
</p>

<p align="center">
  <img src="./media/movies.webp" alt="A merged movie library, with a badge on titles that several servers have" width="45%">
  <img src="./media/movie.webp" alt="A movie with a version selector to choose the server and quality" width="45%">
</p>

<p align="center">
  <img src="./media/servers.png" alt="Server management" width="45%">
  <img src="./media/titles.png" alt="Titles ranked by how many servers have them" width="45%">
</p>

<p align="center"><sub>Three demo servers with sample files. Posters and artwork from <a href="https://www.themoviedb.org/">TMDB</a>.</sub></p>

## How it works

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="./media/how-it-works-dark.svg">
    <img src="./media/how-it-works-light.svg" alt="Your apps browse Jellyswarrm's local index, which the indexer keeps current. Streams come directly from the Jellyfin server (Redirect) or through Jellyswarrm (Proxy)." width="720">
  </picture>
</p>

You browse and press play in Jellyswarrm. Its indexer reads your servers in the background, so most pages open without asking them. How the stream reaches you is set per server:

* **Redirect** – Straight from the Jellyfin server to your app. Your devices must be able to reach that server.
* **Proxy** – Through Jellyswarrm, for servers your devices cannot reach.

## Features

**Watching**

* **Merged libraries** – Libraries with the same name and type become one, or group them yourself on the Libraries page.
* **No duplicates** – A movie, show, album or track that several servers have is listed once. Pick the server and quality with Jellyfin's own version selector, or let Jellyswarrm [preselect the best version](docs/config.md#configuration-options).
* **One home screen** – *Continue Watching*, *Next Up* and *Recently Added* cover all servers, and so do search, genres and studios.
* **Works with your apps** – Jellyswarrm presents itself as a normal Jellyfin server and includes the Jellyfin web client.
* **SyncPlay and remote control** – Watch together and control your other devices, whichever server the media is on.
* **Quick Connect** – Sign in on one device by approving a code on another.

**Running it**

* **Gentle on your servers** – A local index answers most browsing, so Jellyfin is mainly asked for what changed.
* **[User mapping and federation](docs/ui.md#user-management--federation)** – Link existing accounts, or create a user on all your servers at once.
* **[Library statistics](docs/ui.md#library-statistics)** – See what each server holds, its size, and which titles are available where.
* **[Connection speeds](docs/ui.md#connection-speeds)** – Find the slow link between devices, Jellyswarrm and your servers.

**Not supported yet**

* **Automatic bitrate adjustment** – Quality does not adapt to network conditions.
* **Media management** – Libraries and media cannot be added or deleted through Jellyswarrm.

Something not working? Please report it on the [issues page](https://github.com/LLukas22/Jellyswarrm/issues).

---

## Deployment

The easiest way to run Jellyswarrm is with the prebuilt [Docker images](https://github.com/LLukas22?tab=packages&repo_name=Jellyswarrm).
Here’s a minimal `docker-compose.yml` example to get started:

```yaml
services:
  jellyswarrm:
    image: ghcr.io/llukas22/jellyswarrm:latest
    container_name: jellyswarrm
    restart: unless-stopped
    ports:
      - 3000:3000
    volumes:
      - ./data:/app/data
    environment:
      - JELLYSWARRM_USERNAME=admin
      - JELLYSWARRM_PASSWORD=jellyswarrm # ⚠️ Change this in production!
```

Once the container is running, open:

* **Web UI (setup & management):** `http://[JELLYSWARRM_HOST]:[JELLYSWARRM_PORT]/ui`
  – Log in with the username and password you set in the environment variables.
  – From here, you can add your Jellyfin servers and configure user mappings.

* **Bundled Jellyfin Web Client:** `http://[JELLYSWARRM_HOST]:[JELLYSWARRM_PORT]`

For advanced configuration options, check out the [ui](./docs/ui.md) and [configuration](./docs/config.md) documentation.

For `/health`, `/ready`, and Docker health check details, see the [health monitoring documentation](./docs/health-monitoring.md).

---


## Local Development
### Getting Started
To get started with development, you'll need to clone the repository along with its submodules. This ensures you have all the necessary components for a complete build:

```bash
git clone --recurse-submodules https://github.com/LLukas22/Jellyswarrm.git
```

If you've already cloned the repository, you can initialize the submodules separately:

```bash
git submodule init
git submodule update
```


<details open>
<summary><strong>Docker</strong></summary>

The quickest way to get Jellyswarrm up and running is with Docker. Simply use the provided [docker-compose](./docker-compose.yml) configuration:

```bash
docker compose up -d
```

This will build and start the application with all necessary dependencies, perfect for both development and production deployments.

</details>

<details>
<summary><strong>Native Build</strong></summary>

For a native build with the embedded web client, install Rust (the version in
`rust-toolchain.toml`), Node.js 24, and [just](https://just.systems/). Initialize
the UI submodule as shown above, then run:

```bash
just ui
cargo build --locked --release
```

`just ui` runs `npm ci`, builds the production web client, and replaces the
embedded assets in `crates/jellyswarrm-proxy/static/`, including UI version and
commit metadata. Run it again after updating the UI submodule or editing the UI.
Cargo only builds Rust; it never invokes npm or git.

The management UI shows the short commit hash of the build below the version. It
is read from the `.git` directory; when building without one, set
`JELLYSWARRM_BUILD_COMMIT` to the commit hash, or the line is left out.

For Rust-only development, `cargo check`, `cargo clippy`, and `cargo test` work
without Node.js or a UI build. A missing UI gets a development placeholder.
Release builds reject this placeholder: build the real UI with `just ui` first.
For deliberately UI-less release checks only, set
`JELLYSWARRM_ALLOW_PLACEHOLDER_UI=1` (not for deployment).

To run the dependency policy locally, install `cargo-deny` and run `just audit`.
Security advisories and unapproved licenses fail the check. Duplicate versions
and unmaintained transitive dependencies are reported as warnings.

### Local Test Servers

To test Jellyswarrm against six preconfigured Jellyfin instances (two each for
Movies, TV Shows, and Music) and Seerr, run:

```bash
just setup
```

See the [development environment guide](dev/README.md) for URLs, credentials,
commands, Seerr setup, and media licenses. Debug builds
automatically register all six local servers from `data/jellyswarrm.dev.toml`.

### HTTP Contract Tests

Run the web-client API contracts without Docker, a browser, or a UI build:

```bash
just http-test          # Both scenarios, focused regressions and route inventory checks
just http-test-normal   # Separate libraries on connected servers
just http-test-merged   # Merged libraries with deduplicated media
```

The suite follows movies, episodes and audio from library discovery through
media details, playback negotiation, and direct/HLS delivery in proxy and
redirect modes. See the [HTTP test guide](crates/jellyswarrm-proxy/tests/http/README.md)
for coverage and fixture details. These mock-backed tests are separate from
`just integration-test` and the browser integration commands, which use real
Jellyfin servers and media.

</details>

## FAQ  

1. **Why not just add multiple servers directly in the Jellyfin app?**  
   Some Jellyfin apps do support multiple servers, but switching between them can be inconvenient. Jellyswarrm brings everything together in one place and also merges features like *Next Up* and *Recently Added* across all servers. This way, you can easily see what’s new in your own libraries or what your friends have added.  

2. **Will Jellyswarrm work with my existing Jellyfin apps?**  
   Most likely! Jellyswarrm presents itself as a standard Jellyfin server, so most clients should work out of the box. That said, not every Jellyfin client has been tested, so a few may have issues.  

3. **Why use Jellyswarrm instead of mounting a remote library via e.g. SMB?**  
   Jellyswarrm is built to **connect your servers with your friends’ servers** across different networks. Setting up SMB in these cases can be complicated, and performance is often worse. With Jellyswarrm, content is streamed directly from the original server, so all the heavy lifting (like transcoding) happens where the media actually lives.
