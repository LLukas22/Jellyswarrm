<h1 align="center">Jellyswarrm</h1>

<h3 align="center">Many servers. Single experience.</h3>

<p align="center">
<img alt="Logo Banner" src="./media/banner.svg"/>
<br/>
<br/>
<a href="https://www.gnu.org/licenses/old-licenses/gpl-2.0.html">
<img alt="MIT License" src="https://img.shields.io/badge/License-GPL_v2-blue.svg"/>
</a>
<a href="https://github.com/LLukas22/Jellyswarrm/releases">
<img alt="Current Release" src="https://img.shields.io/github/release/LLukas22/Jellyswarrm.svg"/>
</a>
</p>

Jellyswarrm is a reverse proxy that lets you combine multiple Jellyfin servers into one place. If you’ve got libraries spread across different locations or just want everything together, Jellyswarrm makes it easy to access all your media from a single interface.

---

<p align="center">
  <!-- Full-width library view -->
  <img src="./media/library.png" alt="Library" width="90%">
</p>

<p align="center">
  <!-- Side-by-side smaller views, same height -->
  <img src="./media/servers.png" alt="Server Selection" height="250px" style="margin-right:10px;">
  <img src="./media/users.png" alt="User Mappings" height="250px" style="margin-right:10px;">
  <img src="./media/user_page.png" alt="Settings" height="250px">
</p>

## Features

> [!WARNING]
> Jellyswarrm is still in **development**. If you run into issues, please report them on the [GitHub Issues page](https://github.com/LLukas22/Jellyswarrm/issues).

### ✅ Working

* **Unified Library Access** – Browse media from multiple Jellyfin servers in one place.
* **Direct Playback** – Play content straight from the original server without extra overhead.
* **User Mapping** – Link accounts across servers for a consistent user experience.
* **API Compatibility** – Appears as a normal Jellyfin server, so existing apps and tools still work.
* **Server Federation** – Automatically sync users across connected servers.
* **User Page** – Personal dashboard for managing credentials and libraries. 
* **[Bandwidth diagnostics](docs/ui.md#connection-speeds)** – See estimated transfer rates between devices, Jellyswarrm and backend servers on the admin Servers page.
* **QuickConnect** – Sign in on one device by approving the code from another authenticated device.
* **Websocket Support** – Needed for real-time features like SyncPlay 


### ⚠️ In Progress
* **Automatic Bitrate Adjustment** – Stream quality based on network conditions isn’t supported yet.
* **Media Management** – Features like adding or deleting media libraries through Jellyswarrm are not implemented yet.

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
commands, Seerr compatibility status, and media licenses. Debug builds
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
redirect modes. See the [HTTP test guide](crates/jellyswarrm-proxy/src/http_tests/README.md)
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
