import { OutboundWebSocketMessageType } from '@jellyfin/sdk/lib/websocket';
import { ServerConnections } from 'lib/jellyfin-apiclient';
import Events from 'utils/events';
import { queryClient } from 'utils/query/queryClient';

// This entry runs outside Jellyfin's Babel rules. Keep it compatible with TV browsers.
function subscribe(client) {
    var timer;
    client.subscribe([OutboundWebSocketMessageType.LibraryChanged], function (message) {
        if (!message.Data || !message.Data.ViewsChanged) return;
        var userId = client.getCurrentUserId();
        // Coalesce the mapping change and completion of a fast backend login.
        clearTimeout(timer);
        timer = setTimeout(function () {
            if (!userId || client !== ServerConnections.currentApiClient()
                || userId !== client.getCurrentUserId()) return;

            var views = { queryKey: ['User', userId, 'Views'] };
            // A request started before the change could still return the old list.
            queryClient.cancelQueries(views).then(function () {
                return queryClient.invalidateQueries(views);
            }).then(function () {
                // Use HomeTab's normal refresh path without reloading the player.
                var home = document.querySelector('#homeTab .sections');
                if (home) home.dispatchEvent(new Event('settingschange'));
            });
        }, 150);
    });
}

ServerConnections.getApiClients().forEach(subscribe);
Events.on(ServerConnections, 'apiclientcreated', function (_, client) { subscribe(client); });
