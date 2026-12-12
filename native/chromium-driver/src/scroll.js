function (url, plan) {
    // The receiver is the captured native scrolling element in the isolated main frame.
    const node = this;
    const readNode = name => Reflect.get(Node.prototype, name, node);
    const readElement = name => Reflect.get(Element.prototype, name, node);
    if (Reflect.get(Document.prototype, 'URL', document) !== url ||
        Reflect.get(Document.prototype, 'scrollingElement', document) !== node ||
        readNode('ownerDocument') !== document || !readNode('isConnected')) {
        return {status: 'stale'};
    }
    const height = readElement('clientHeight');
    const extent = readElement('scrollHeight');
    const dimension = value => Number.isInteger(value) && value >= 0 && value <= 0x7fffffff;
    if (!plan) return dimension(height) && dimension(extent)
        ? {status: 'ready', height, extent} : {status: 'limited'};
    if (height !== plan.height || extent !== plan.extent) return {status: 'stale'};
    const before = readElement('scrollTop');
    Reflect.apply(Element.prototype.scrollBy, node, [{top: plan.delta, behavior: 'instant'}]);
    return {status: 'applied', before, after: readElement('scrollTop')};
}
