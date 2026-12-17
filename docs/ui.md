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
   - **Streaming** – Choose `Redirect` when clients can reach that Jellyfin server directly, or `Proxy` when the stream must pass through Jellyswarrm.  

5. Click **Add** to save the server.  

You can change the streaming mode for an existing server directly from the server list. To remove a server, simply click the **Delete** button next to the one you want to remove.  

#### Federarated Servers

<p align="center">
  <img src="./images/federated.png" alt="Add User with Federation" width="90%">
</p>


After you add a server, you can optionally provide admin credentials. This allows Jellyswarrm to create and manage user accounts on that server automatically when using the federation features. Simply press the admin icon next to the server entry and enter the admin username and password for that Jellyfin instance.



### Connection speeds

Expand **Connection speeds** below the server list to see how fast Jellyswarrm can reach each backend. Pick a user at the top to add that user's recent devices on the left, with Jellyswarrm in the middle and every configured backend on the right. A number distinguishes devices with the same name. The graph shows saved observations from the last 24 hours immediately. It checks for new results every 750 ms while backend tests run, then every 30 seconds. Narrow screens show the connections as a list.

<p align="center">
  <img src="./images/connection_speeds.png" alt="Connection speeds for one user" width="90%">
</p>

| Connection | How to read it |
|---|---|
| Device to Jellyswarrm | The client's own speed test takes precedence. Jellyswarrm estimates the rate from the gap between consecutive test requests, then falls back to test response timing or a proxied media transfer. The latter can be limited by the backend. A backend still answers the client's speed test, so automatic quality accounts for both connections. Only Jellyswarrm's reply is timed here. |
| Jellyswarrm to backend | Jellyswarrm times incoming media and eligible uncached API response bodies. It skips media intervals where more than 20% of the time went to waiting for the downstream reader. Opening the graph also runs a short speed test against backends without a rate from the last 15 minutes, including redirect-only ones. It requests 500 KB, then 4 MB on fast links. A transfer can end early after 250 ms and at least 128 KB. At least one user must be signed in on that backend. |
| Dashed line from device to backend | An estimate for a device streaming straight from this backend in Redirect mode. Jellyswarrm never sees that traffic and works it out from playback reports. See below. Changing the server to Proxy mode hides the line. |
| Faint line | **Testing…** indicates a queued or running test. **No login** means the backend needs a signed-in user. **Test failed** means the probe did not return a usable sample. **No sample** means no qualifying transfer was observed for that link. |

The dashboard itself sends no client speed test. A device that streams directly to a backend may have a direct estimate but no device-to-Jellyswarrm sample until it runs a bitrate test or uses a proxied stream. For bitrate tests Jellyswarrm matches the requested sizes in sequence and measures the actual bytes delivered, including any padding from Jellyfin.

Signed-in users get the same graph below the connected servers on their own **Servers** page. It shows only their own devices and the servers they are connected to.

Hover over a rate to see the source and age. Rates describe recent transfers. Network latency, socket buffers, transcoding and player pacing can affect them. Jellyswarrm never substitutes a playback limit or the client's speed test for the speed of a direct connection. Backend speed tests run only while someone views the graph, one backend at a time, using the most recent user login for that server. The graph does not change quality or routing.

SQLite stores the latest backend rate per server and keeps device profiles separately by user, device ID, destination, delivery mode and source. These include client bitrate limits for diagnostics. Rates older than 24 hours disappear from the graph. Deleting the corresponding server or user removes its profiles. Writes are best effort so a busy database cannot stall playback.

#### Direct connection estimates

Jellyswarrm multiplies the seconds of media a player receives per second by the stream's bitrate. Three uninterrupted readings, about 30 seconds of playback, are needed. Pauses and seeks start over.

| Shown as | Meaning |
|---|---|
| `28.5 Mbps` | The connection set the pace: an original file was still filling the player's buffer, or playback stalled waiting for data. Needs a client that reports its buffer, such as Jellyfin Web. |
| `8.0 Mbps played` | Playback advanced while the buffer stayed fixed. The file may already be fully downloaded. This shows the playback rate only when no direct speed estimate is available. |
| `≥ 8.0 Mbps` | Playback kept up, so the connection carries at least this much. It may be far faster. Works for clients that do not report their buffer. |

Network estimates for transcodes always show `≥`, because the backend's encoder can be what holds them back. Their rate assumes the transcode reaches its target bitrate, so simple scenes can make it too high. Files whose bitrate varies a lot also give rougher numbers.

#### Optional client report

An integration can send an authenticated `POST /Playback/BandwidthReport` with a JSON body such as `{"ServerId":2,"Bytes":1000000,"ElapsedMs":500}`. Use Jellyswarrm's numeric backend ID and the actual downloaded byte count and elapsed milliseconds. The caller needs a session on that backend. Valid ranges are 100,000–100,000,000 bytes and 10–120,000 ms. The example yields 16 Mbps. A 202 response acknowledges the report for asynchronous processing.

### Library statistics

**Statistics → Overview** shows item counts per host, media size and changes since the previous scan. Expand a scanned host for its library breakdown.

**Statistics → Titles** lists every movie and series (including anime), ranked by how many hosts have it. Search by name, filter by type, or pick HD, 4K or HDR to rank by the hosts offering that format. Expand a title to see its hosts. Several editions on one host count once.

Counts and titles come from the local index, so they need no scan. Whenever Jellyswarrm indexes the library of a linked user, it records which items that host has. A host combines everything its linked users can see. New and removed media show up with the next index refresh.

![Counts from the local index, before any scan, with sample data](./images/statistics-index.png)

The index does not hold file sizes or video formats. Choose **Scan hosts** to read them. They are stored only for these pages. Media added since the last scan counts as a file without a size until the next one. If a scan fails, the previous one stays visible.

A scan signs in with the host’s saved admin account, or else with the accounts your users linked to that host. Without an admin account, libraries hidden from all linked users are missing from the figures, and the host shows **Scanned via linked users**. An admin scan adds those libraries too. A host with an admin account but no linked user is filled in by the scan alone, as is every host when the catalog cache is turned off.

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

Users can also link their own accounts from **Connected Servers** in the Jellyswarrm UI. For an available server, choose **Connect**, then select **Password** or **Quick Connect** in the dialog. Quick Connect displays a code to approve in an already signed-in Jellyfin client on that *backend* server, where Quick Connect must be enabled. The code is temporary; Jellyswarrm saves the resulting backend access token for future logins. If the token is revoked, choose **Reconnect** on the connected server and select either sign-in method. Expired codes or connection errors can be retried from the dialog. Jellyfin does not provide a refresh token for this flow. Existing Jellyfin app sessions may need to sign in to Jellyswarrm again to pick up a newly linked server.

Mapping credentials and backend tokens in per-client authorization sessions are encrypted using separate purpose-specific keys derived from the persistent `session_key` in `jellyswarrm.toml`. Back up that configuration file together with the database: losing or changing `session_key` makes encrypted mappings and sessions unreadable. Existing session tokens are encrypted on startup; existing mappings are upgraded when they can be decrypted, or after successful backend authentication if a legacy plaintext password resembles encrypted data. New local user passwords are stored with salted Argon2id hashes. Existing SHA-256 login hashes are upgraded after a successful login, once their legacy mappings have been safely re-encrypted. The admin password is still held in the administrator's configuration: protect that file and check permissions on existing installations (newly saved files use owner-only permissions on Unix).

Login-time migration also supports legacy mappings encrypted with the original raw password. Password hashing and verification run on blocking workers with bounded concurrency. Before changing a local password, Jellyswarrm validates any remaining ambiguous legacy password mappings directly with their backend servers. If validation fails, the local password stays unchanged and the UI asks you to check server connectivity or reconnect the affected accounts from **Connected Servers**, then retry.

---

### Removing Users or Mappings

To remove a user or unlink a specific server mapping, simply press the **Delete** button next to the entry you want to remove.

When deleting a user, you can optionally choose to **Delete from all servers**, which will attempt to remove the user account from all connected Jellyfin instances where the admin has access.  


## Browsing and refreshing libraries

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
- **Add Server Name to Title** – When enabled, Jellyswarrm will append the server name to media titles in the format:  
  `Title [Server Name]`.  
