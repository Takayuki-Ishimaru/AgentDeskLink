function (url, request) {
    // `this` is the observed control in its isolated world. Without a request the function reads the
    // dimensions of the control and of every ancestor up to the document; with one it scrolls the
    // single element the plan chose, after reading the same facts again. No page function is called.
    const node = this;
    const nodeGet = (target, name) => Reflect.get(Node.prototype, name, target);
    const elementGet = (target, name) => Reflect.get(Element.prototype, name, target);
    if (!(node instanceof Element) || Reflect.get(Document.prototype, 'URL', document) !== url ||
        nodeGet(node, 'ownerDocument') !== document || !nodeGet(node, 'isConnected')) {
        return {status: 'stale'};
    }
    const dimensions = target => [elementGet(target, 'clientHeight'), elementGet(target, 'scrollHeight')];
    const snapshot = () => {
        const targets = [];
        const candidates = [];
        let current = node;
        while (current && targets.length < 10000) {
            targets.push(current);
            const overflow = Reflect.apply(CSSStyleDeclaration.prototype.getPropertyValue,
                getComputedStyle(current), ['overflow-y']);
            candidates.push([...dimensions(current), overflow]);
            const parent = nodeGet(current, 'parentElement');
            const root = parent ? null : Reflect.apply(Node.prototype.getRootNode, current, []);
            current = parent ?? (root instanceof ShadowRoot ? Reflect.get(ShadowRoot.prototype, 'host', root) : null);
        }
        const scroller = Reflect.get(Document.prototype, 'scrollingElement', document);
        return {scroller, targets,
            facts: {candidates, document: scroller ? dimensions(scroller) : null, limited: current !== null}};
    };
    const now = snapshot();
    if (!request) return {status: 'ready', facts: now.facts};
    const {plan, facts} = request;
    if (JSON.stringify(now.facts) !== JSON.stringify(facts)) return {status: 'stale'};
    const target = plan.index === null ? now.scroller : now.targets[plan.index];
    if (!target || !nodeGet(target, 'isConnected') || elementGet(target, 'clientHeight') !== plan.height) {
        return {status: 'stale'};
    }
    const before = elementGet(target, 'scrollTop');
    Reflect.apply(Element.prototype.scrollBy, target, [{top: plan.delta, behavior: 'instant'}]);
    return {status: 'applied', before, after: elementGet(target, 'scrollTop')};
}
