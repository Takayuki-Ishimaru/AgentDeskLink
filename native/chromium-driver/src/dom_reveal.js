function reveal(url) {
  // Runs in the isolated world with `this` bound to the observed backend node, after the action was
  // authorized and just before it is dispatched. A control whose centre is outside the viewport of
  // its document, or of any document above it, is scrolled to the middle of the screen with an
  // instant native scroll; no page function is called. The action proves the control again after it.
  const element = this;
  const read = (prototype, property, receiver) => Reflect.get(prototype, property, receiver);
  if (
    !(element instanceof HTMLElement) ||
    read(Node.prototype, 'ownerDocument', element) !== document ||
    !read(Node.prototype, 'isConnected', element) ||
    read(Document.prototype, 'URL', document) !== url ||
    !Element.prototype.checkVisibility.call(element, { opacityProperty: true, visibilityProperty: true })
  ) {
    return 'stale';
  }
  const box = Element.prototype.getBoundingClientRect.call(element);
  if (box.width <= 0 || box.height <= 0) return 'stale';
  let win = window,
    x = box.x + box.width / 2,
    y = box.y + box.height / 2;
  let inside = true;
  for (let depth = 0; depth < 16 && inside; depth++) {
    inside = x >= 0 && y >= 0 && x < win.innerWidth && y < win.innerHeight;
    if (!inside || win.parent === win) break;
    const host = win.frameElement;
    // An opaque or cross-origin frame is never scrolled from here.
    if (!host) return 'stale';
    const hostBox = Element.prototype.getBoundingClientRect.call(host);
    x += hostBox.x + read(Element.prototype, 'clientLeft', host);
    y += hostBox.y + read(Element.prototype, 'clientTop', host);
    win = read(Document.prototype, 'defaultView', read(Node.prototype, 'ownerDocument', host));
  }
  if (inside) return 'visible';
  Element.prototype.scrollIntoView.call(element, { block: 'center', inline: 'center', behavior: 'instant' });
  return 'revealed';
}
