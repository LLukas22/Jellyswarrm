(() => {
    const timers = new WeakMap();

    document.addEventListener('toggle', event => {
        const panel = event.target;
        if (!panel.matches('.bandwidth-panel')) return;
        clearTimeout(timers.get(panel));
        if (!panel.open) return;
        htmx.trigger(panel.querySelector('.bandwidth-results'), 'measure');
    }, true);

    document.addEventListener('htmx:afterRequest', event => {
        const graph = event.detail.elt;
        if (!graph.matches('.bandwidth-results')) return;
        const panel = graph.closest('details');
        if (!panel?.open) return;
        clearTimeout(timers.get(panel));
        if (event.detail.failed) graph.textContent = 'Could not load connections. Retrying…';
        const delay = graph.querySelector('[data-pending]') ? 750 : 30000;
        timers.set(panel, setTimeout(() => {
            if (panel.isConnected && panel.open) htmx.trigger(graph, 'measure');
        }, delay));
    });
})();
