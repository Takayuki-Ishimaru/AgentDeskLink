function verifyControlFacts(expectedDialog) {
  // Runs in the isolated world with `this` bound to the observed backend node. It recomputes the
  // accessible name of the enclosing dialog from the live DOM, with the same rules as the DOM
  // snapshot reader in control_context.rs, and applies only when the name is unchanged. A control
  // in a nested document continues through its frame elements: the dialog that holds the frame
  // element is the dialog of the control, and a protected ancestor of the frame protects it.
  const element = this;
  const read = (prototype, property, receiver) => Reflect.get(prototype, property, receiver);
  const attribute = (node, key) => Element.prototype.getAttribute.call(node, key);
  const matches = (node, selector) => Element.prototype.matches.call(node, selector);
  const collapse = text => text.split(/\s+/).filter(Boolean).join(' ');
  // The element above `node`: its parent, or the frame element that holds its document. False when
  // the document is nested but its frame element is out of reach (an opaque or cross-origin frame).
  const above = node => {
    const parent = read(Node.prototype, 'parentElement', node);
    if (parent) return parent;
    const owner = read(Node.prototype, 'ownerDocument', node);
    const view = owner && read(Document.prototype, 'defaultView', owner);
    if (!view || view.parent === view) return null;
    return view.frameElement ?? false;
  };
  const protectedChain = node => {
    for (let depth = 0; node && depth < 4096; depth++) {
      if (
        matches(node, '[hidden], [inert], [data-adl-sensitive]') ||
        attribute(node, 'aria-hidden')?.trim().toLowerCase() === 'true' ||
        ['secret', 'unknown'].includes(attribute(node, 'data-adl-classification')?.trim().toLowerCase())
      ) {
        return true;
      }
      node = above(node);
      if (node === false) return true;
    }
    return false;
  };
  const textOf = source => {
    let out = '';
    let budget = 4096;
    const walk = node => {
      if (budget-- <= 0) return;
      const type = read(Node.prototype, 'nodeType', node);
      if (type === 3) {
        out += ' ' + read(CharacterData.prototype, 'data', node);
      } else if (type === 1) {
        if (matches(node, 'option,optgroup,datalist,script,style,template,noscript')) return;
        for (
          let child = read(Node.prototype, 'firstChild', node);
          child;
          child = read(Node.prototype, 'nextSibling', child)
        )
          walk(child);
      }
    };
    walk(source);
    return collapse(out);
  };
  if (!(element instanceof Element) || !read(Node.prototype, 'isConnected', element)) return 'stale';
  let node = above(element);
  for (let depth = 0; node !== null; node = above(node)) {
    if (node === false || ++depth > 4096) return 'stale';
    if (!matches(node, 'dialog,[role="dialog" i],[role="alertdialog" i]')) continue;
    // The dialog may belong to a parent document: its names are looked up there.
    const owner = read(Node.prototype, 'ownerDocument', node);
    const ids = (attribute(node, 'aria-labelledby') ?? '').split(/[ \t\n\r\f]+/).filter(Boolean);
    if (ids.length > 16) return 'stale';
    const named = ids.map(id => Document.prototype.getElementById.call(owner, id)).filter(Boolean);
    const heading = Element.prototype.querySelector.call(node, 'h1,h2,h3,h4,h5,h6,[role="heading" i]');
    if ([...named, ...(heading ? [heading] : [])].some(protectedChain)) return 'stale';
    const label = attribute(node, 'aria-label')?.trim();
    let text;
    if (label) {
      text = label;
    } else {
      const referenced = named.map(textOf).filter(Boolean);
      text = referenced.length ? referenced.join(' ') : heading ? textOf(heading) : '';
    }
    const name = Array.from(collapse(text)).slice(0, 512).join('');
    return name === expectedDialog ? 'applied' : 'stale';
  }
  return expectedDialog === null ? 'applied' : 'stale';
}
