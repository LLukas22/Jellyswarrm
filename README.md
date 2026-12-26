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

Jellyswarrm is a reverse proxy that lets you combine multiple Jellyfin servers into one place. If you've got libraries spread across different locations, or want to share with friends, you can access all of it from a single interface with one login.

<p align="center">
  <img src="./media/home.webp" alt="Jellyfin home screen with the libraries of three servers" width="90%">
</p>

<p align="center">
  <img src="./media/movies.webp" alt="Merged movie library with a badge on titles that several servers have" width="45%">
  <img src="./media/movie.webp" alt="Choosing the server and quality in the version selector" width="45%">
</p>

<p align="center">
  <img src="./media/servers.png" alt="Managing the connected Jellyfin servers" width="45%">
  <img src="./media/titles.png" alt="Titles ranked by how many servers have them" width="45%">
</p>

<p align="center"><sub>Three demo servers with sample files. Posters and artwork from <a href="https://www.themoviedb.org/">TMDB</a>.</sub></p>

## Features

* **Unified library access** – Browse and search the media of all your servers in one place, including *Continue Watching*, *Next Up* and *Recently Added*.
* **Merged duplicates** – Movies, shows and music that several servers have are listed once. Pick the server and quality with Jellyfin's version selector.
* **Virtual libraries** – Libraries with the same name and type are combined automatically, or you can group them yourself.
* **Direct playback** – Play straight from the original server, or through Jellyswarrm if your device can't reach it.
* **API compatibility** – Appears as a normal Jellyfin server, so existing apps still work. The Jellyfin web client is included.
* **User mapping and federation** – Link existing accounts, or create a user on all connected servers at once.
* **Quick Connect, SyncPlay and remote control** – Work across all connected servers.
* **Statistics** – See what each server holds and how fast the connections are.

Not supported yet:

* **Automatic bitrate adjustment** – Quality does not adapt to your connection.
* **Media management** – You can't add or delete libraries or media through Jellyswarrm.

If you run into issues, please report them on the [issues page](https://github.com/LLukas22/Jellyswarrm/issues).

## How it works

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="./media/how-it-works-dark.svg">
    <img src="./media/how-it-works-light.svg" alt="Your apps browse Jellyswarrm's local index, which the indexer keeps current. Streams come directly from the Jellyfin server (Redirect) or through Jellyswarrm (Proxy)." width="720">
  </picture>
</p>

Jellyswarrm indexes your libraries in the background and answers most browsing from that index. For playback you choose a mode per server:

* **Redirect** sends the player straight to the Jellyfin server. Your devices must be able to reach it.
* **Proxy** passes the stream through Jellyswarrm. Use it if your devices can't reach the server or shouldn't get its access token.

## Deployment

Save this as `docker-compose.yml` and change the password:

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
      - JELLYSWARRM_PASSWORD=change-me
```

Start it with `docker compose up -d`, then:

1. Open `http://localhost:3000/ui` and sign in with the username and password from above.
2. [Add your Jellyfin servers](docs/ui.md#adding-servers) and [set up your users](docs/ui.md#user-management--federation).
3. Open `http://localhost:3000` in the browser, or enter the address in your Jellyfin app.

From another device, use the name or IP address of the machine running Jellyswarrm instead of `localhost`.

More documentation: [admin interface](docs/ui.md), [configuration](docs/config.md), [health checks](docs/health-monitoring.md).

## Local Development

The [development guide](dev/README.md) covers the build in detail, the local test servers and the tests.

<details>
<summary><strong>Docker</strong></summary>

```bash
git clone --recurse-submodules https://github.com/LLukas22/Jellyswarrm.git
cd Jellyswarrm
docker compose up -d
```

This builds the image from your checkout and starts it.

</details>

<details>
<summary><strong>Native build</strong></summary>

Clone the repository as above and install Rust (the version in `rust-toolchain.toml`), Node.js 24 and [just](https://just.systems/). Then run:

```bash
just ui
cargo build --locked --release
```

</details>

## FAQ

<details>
<summary><strong>Why not just add multiple servers directly in the Jellyfin app?</strong></summary>

Some Jellyfin apps support multiple servers, but you have to switch between them. Jellyswarrm shows everything in one place and merges rows like *Next Up* and *Recently Added*, so you also see what your friends have added.

</details>

<details>
<summary><strong>Will Jellyswarrm work with my existing Jellyfin apps?</strong></summary>

Most likely. Jellyswarrm presents itself as a standard Jellyfin server, so most clients should work. Not every client has been tested, so a few may have issues.

</details>

<details>
<summary><strong>Why use Jellyswarrm instead of mounting a remote library via e.g. SMB?</strong></summary>

Jellyswarrm is built to connect your servers with your friends' servers across different networks, where SMB can be complicated to set up. The media stays on the original server, which also does the transcoding.

</details>
