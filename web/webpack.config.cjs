// Extend Jellyfin Web without changing the upstream checkout.
const config = require('../ui/webpack.prod.js');
config.entry['main.jellyfin'] = [
    config.entry['main.jellyfin'],
    require.resolve('./library-refresh.js')
];
module.exports = config;
