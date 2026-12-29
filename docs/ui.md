# Jellyswarrm UI Documentation

## Admin Interface Overview

The Admin Interface is displayed when you log in with an administrator account. It provides tools to manage connected Jellyfin servers, user accounts, and global settings for your Jellyswarrm instance.

### Adding Servers  

<p align="center">
  <img src="./images/servers.png" alt="Servers" width="90%">
</p>  

To connect your Jellyfin servers to Jellyswarrm, follow these steps:  

1. Open the Jellyswarrm Web UI in your browser:  
   `http://[JELLYSWARRM_HOST]:[JELLYSWARRM_PORT]/ui`  

2. Log in with the username and password you set in the environment variables during deployment.  

3. Go to the **Servers** section.  

4. Fill in the required details:  
   - **Server Name** – A friendly display name for the server.  
   - **Jellyfin URL** – The full URL to your Jellyfin server (e.g. `http://jellyfin.example.com`).  
   - **Priority** – A number from 1 to 999; **higher numbers win** (a server with 50 is preferred over one with 2). When several servers could answer, Jellyswarrm prefers the one with the highest priority: it is tried first when a user signs in (including Quick Connect), it answers requests the proxy does not handle itself (such as branding and theming), and for media found on several servers it decides whose metadata is shown and which version is listed first and played by default. Servers with the same priority are ordered by name.  
   - **Streaming** – Choose `Redirect` for direct audio, video and file downloads. Jellyswarrm rewrites HLS playlists with direct media URLs carrying the Jellyfin token. Clients must reach the server directly. Choose `Proxy` to relay media through Jellyswarrm.

5. Click **Add** to save the server.  

The **Status** column shows whether a server is online. Hover over it, or over one of the icons beside it, for details:

- **Lightning bolt** – A WebSocket is connected, so the server announces changes right away.
- **Arrows** – There is no WebSocket, and the details say why. While the server is in use, Jellyswarrm looks for changes every 5 minutes instead (`catalog_cache_fresh_secs`). If the server is behind a reverse proxy, check that this passes WebSockets on.
- **Plug** – Not connected, or about to connect.
- **Shield** – The server is [federated](#federated-servers).

You can change the streaming mode for an existing server directly from the server list. To remove a server, simply click the **Delete** button next to the one you want to remove.  

#### Federated Servers

<p align="center">
  <img src="./images/federated.png" alt="Two federated servers and one without admin credentials" width="90%">
</p>


After you add a server, you can optionally provide admin credentials. This allows Jellyswarrm to create and manage user accounts on that server automatically when using the federation features. Simply press the admin icon next to the server entry and enter the admin username and password for that Jellyfin instance.



### Connection speeds

Expand **Connection speeds** below the server list to see how fast Jellyswarrm reaches each backend. Pick a user to add their recent devices. Signed-in users get the same graph on their own **Servers** page, limited to their own devices and connected servers.

<p align="center">
  <img src="./images/connection_speeds.png" alt="Connection speeds for one user" width="90%">
</p>

| Connection | Where the speed comes from |
|---|---|
| Device to Jellyswarrm | The client's own speed test, or else a proxied stream, which the backend can slow down too. |
| Jellyswarrm to backend | Proxied streams, unless the client was what slowed them down. Opening the graph also tests backends without a rate from the last 15 minutes, using the latest user login there. |
| Dashed line from device to backend | An estimate from playback reports for direct connections in Redirect mode. |

Hover over a rate to see its source and age. Rates older than 24 hours disappear. They are estimates: latency, buffers and transcoding all affect them. The graph does not change quality or routing.

For direct connections, Jellyswarrm multiplies the seconds of media a player receives per second by the stream's bitrate. This takes about 30 seconds of playback without pauses or seeks.

| Shown as | Meaning |
|---|---|
| `28.5 Mbps` | The connection set the pace: the player was still filling its buffer, or stalled waiting for data. Needs a client that reports its buffer, such as Jellyfin Web. |
| `≥ 8.0 Mbps` | Playback kept up, so the connection carries at least this much. Always used for transcodes, which the backend's encoder can hold back. |
| `8.0 Mbps played` | The file was already buffered. This is its playback rate, as the speed is unknown. |

### Library statistics

**Statistics → Overview** shows item counts per host, media size and changes since the previous scan. Expand a scanned host for its library breakdown.

**Statistics → Titles** lists every movie and series (including anime), ranked by how many hosts have it. Search by name, filter by type, or pick HD, 4K or HDR to rank by the hosts offering that format. Expand a title to see its hosts. Several editions on one host count once.

Counts and titles come from the local index, so they need no scan. A host combines everything its linked users can see. New and removed media show up as soon as the index has them. The index of a host that is offline when Jellyswarrm starts is not available until the host is back. Until then, only the figures of its last scan are shown.

![Counts from the local index, before any scan, with sample data](./images/statistics-index.png)

The index does not hold file sizes or video formats. Choose **Scan hosts** to read them. They are stored only for these pages. Media added since the last scan counts as a file without a size until the next one. If a scan fails, the previous one stays visible. A page that does not arrive in time is asked for again in smaller parts. A library that changes while it is read is still counted, each item once, and the host shows **Library changed during scan**; scan again for exact figures.

A scan signs in with the host’s saved admin account, or else with the accounts your users linked to that host. Without an admin account, libraries hidden from all linked users are missing from the figures, and the host shows **Scanned via linked users**. An admin scan adds those libraries too. A host with an admin account but no linked user is filled in by the scan alone.

While a scan runs, Overview shows a progress bar for each host with the library being read. The scan continues if you leave the page, and each host’s results are saved as soon as it finishes. Up to three hosts are scanned at a time.

![Scan progress for each host with sample data](./images/statistics-scan.png)

Titles match across shared TMDb, IMDb or TVDB IDs. Entries without provider IDs match by title and year.

![Library statistics overview with sample data](./images/statistics.png)

![Searchable title list with sample data](./images/statistics-titles.png)

### User Management & Federation

Jellyswarrm allows you to link users across multiple Jellyfin servers into a single unified account. This way, users can log in once and access media from all their connected servers seamlessly.

---

### Adding Users

#### Federation (Recommended)
When creating a new user in Jellyswarrm via the Admin UI, you can check the **Enable Federation** option.

<p align="center">
  <img src="./images/add_user.png" alt="Add User with Federation" width="90%">
</p>

This will automatically:
1. Create the user on all connected Jellyfin servers (requires Admin credentials to be configured for those servers).
2. Set the same password for all of them.
3. Automatically create the server mappings in Jellyswarrm.

This ensures that the user exists everywhere and is ready to use immediately without manual configuration.

#### Automatic Mapping (Login)
If `auto_create_users_on_login` is enabled, users who already exist on one or more connected servers can log in directly with their existing Jellyfin credentials. Jellyswarrm will automatically create a local user and set up the necessary server mappings.

If the same username and password exist on multiple servers, Jellyswarrm will link those accounts together automatically (only while this setting is enabled). This provides a smooth experience, giving the user unified access to all linked servers.

#### Manual Creation
To manually create a user in Jellyswarrm without federation:

1. Open the Jellyswarrm Web UI in your browser:
   `http://[JELLYSWARRM_HOST]:[JELLYSWARRM_PORT]/ui`
2. Log in with the admin credentials you set during deployment.
3. Navigate to the **Users** section.
4. Define a **username** and **password** for the new user.
5. Uncheck **Enable Federation** if you only want to create the user locally in Jellyswarrm.
6. Click **Add** to create the user.

---

### Adding Server Mappings to a User

<p align="center">
  <img src="./images/add_mapping.png" alt="Add Mapping" width="90%">
</p>

Once at least one server has saved admin credentials, go to **Users** and choose **Browse server accounts** to see which Jellyfin accounts are linked to local users. Search by either username, filter by server, or select **Unlinked only**. Each server loads independently using its saved admin credentials. Use **Refresh** beside a server to retry it.

To link an existing Jellyfin account to a local user:

1. Under that user’s **Add server mapping**, select **Choose server account**. The button appears when at least one server with saved admin credentials is still unmapped for this user.
2. Choose an account to fill in the server and username. You can also enter them manually, even without server admin credentials.
3. Review the selection and enter the Jellyfin password. Leave it blank for a passwordless account.
4. Select **Add** to validate and save the mapping. Browsing and choosing accounts alone make no changes.

Users can also link their own accounts from **Connected Servers** in the Jellyswarrm UI. For an available server, choose **Connect**, then select **Password** or **Quick Connect** in the dialog. Quick Connect displays a code to approve in an already signed-in Jellyfin client on that *backend* server, where Quick Connect must be enabled. The code is temporary; Jellyswarrm saves the resulting backend access token for future logins. If the token is revoked, choose **Reconnect** on the connected server and select either sign-in method. Expired codes or connection errors can be retried from the dialog. Jellyfin does not provide a refresh token for this flow.

Mapping credentials and backend tokens in per-client authorization sessions are encrypted using separate purpose-specific keys derived from the persistent `session_key` in `jellyswarrm.toml`. Back up that configuration file together with the database: losing or changing `session_key` makes encrypted mappings and sessions unreadable. Existing session tokens are encrypted on startup; existing mappings are upgraded when they can be decrypted, or after successful backend authentication if a legacy plaintext password resembles encrypted data. New local user passwords are stored with salted Argon2id hashes. Existing SHA-256 login hashes are upgraded after a successful login, once their legacy mappings have been safely re-encrypted. Management passwords in the configuration file are upgraded to Argon2id. Saved backend administrators use a separate key derived from `session_key`. See [administrator credentials](config.md#administrator-credentials) before upgrading.

When a user changes their password in a Jellyfin client or under **Change Password** in the Jellyswarrm UI, Jellyswarrm changes it on every connected server that uses the same password as the Jellyswarrm login, and then for Jellyswarrm itself. Servers connected with a different password or with Quick Connect stay unchanged. If one of the servers is unavailable, nothing is changed. If a server fails later, an error is reported and the Jellyswarrm password stays the same, but servers that were already changed keep the new password. All of them stay connected; repeating the change with the same new password completes it. If other Jellyswarrm users have linked the same backend account with the same password, their connections are updated as well, but not their Jellyswarrm passwords. Their Quick Connect links to that account end, because Jellyfin signs out all other sessions of the account. Resetting a password to blank from a client is not supported.

Login-time migration also supports legacy mappings encrypted with the original raw password. Password hashing and verification run on blocking workers with bounded concurrency. Before changing a local password, Jellyswarrm validates any remaining ambiguous legacy password mappings directly with their backend servers. If validation fails, the local password stays unchanged and the UI asks you to check server connectivity or reconnect the affected accounts from **Connected Servers**, then retry.

---

### A newly linked server is missing from a player

An online server still needs a mapping for each user.

1. Open **Servers** as the affected user. Under **Your Connected Servers**, look for a checkmark beside the expected Jellyfin username. For **Available Servers**, choose **Connect**. If Jellyfin rejected the saved credentials, choose **Reconnect**.
2. Check **Media** → **My Media**. If a library is missing, verify access directly in Jellyfin. [Automatic grouping](#browsing-and-refreshing-libraries) can combine matching libraries in a player.
3. Once Jellyswarrm reads the libraries, the bundled web client refreshes Home over an active WebSocket. On a TV, reopen the app. If needed, sign out and back in on that device.

### Removing Users or Mappings

To remove a user or unlink a specific server mapping, simply press the **Delete** button next to the entry you want to remove.

When deleting a user, you can optionally choose to **Delete from all servers**, which will attempt to remove the user account from all connected Jellyfin instances where the admin has access.  


## Browsing and refreshing libraries

<p align="center">
  <img src="./images/libraries.png" alt="Real libraries grouped into virtual libraries" width="90%">
</p>

With **Automatic grouping**, libraries whose names and types match appear as one.
To combine others, create a virtual library on the admin **Libraries** page and
drag real libraries into it.

Everyone sees all libraries of their mapped servers. To hide some from a user,
open **User access** on the **Libraries** page, choose the user, click the
libraries they should not see and press **Save**. With **All libraries**, ones
added to that server later are visible too; with **Selected only** they stay
hidden until you select them. Users only see their own playlists if **Playlists**
is selected too. Only limited users are listed.

**My Media** shows each mapped server separately. Recently viewed folders and
counts appear when the page opens. Uncached servers load independently, and
opening a folder loads its first 20 items. An unavailable count is omitted.

The admin **Libraries** page shows saved groups and discovered libraries
immediately. A background check looks for changes. Choose **Refresh libraries**
to request a fresh inventory from every backend. Only a successful inventory
from a server administrator can remove missing libraries from the shared
admin board. Mapped accounts contribute only the folders they can see.

For each viewer, automatic and manual groups use the latest complete folder
list fetched with that viewer’s account on each server. A successful empty
list removes that server’s folders for the viewer. A failed request keeps the
last known list. Filtered results cannot erase folders from a complete list.

Both pages use library notifications from active Jellyfin sessions. Changes
appear on the next request. Without notifications, the next request after
30 seconds checks again. Reload an open page to see the latest results.

## Global Settings  

<p align="center">
  <img src="./images/settings.png" alt="Settings" width="90%">
</p>  

The **Settings** section lets you configure global options that affect how Jellyswarrm appears to your users and clients:  

- **Public Address** – The external address reported to Jellyfin clients.  
- **Server Name** – The display name shown to users when they log in.  
- **Add Server Names to Media** – When enabled, Jellyswarrm will append the server name to media titles in the format:  
  `Title [Server Name]`.  
- **Auto Create Users On Login** – See [Automatic Mapping](#automatic-mapping-login).  
- **Merge Duplicate Movies, Shows and Music Across Servers** and **Preselect the Best Version** – See `deduplicate_media` and `prefer_best_version` in [config.md](config.md).  
